//! Scoped endpoint output for one explicitly addressed UI command.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use tau_proto::{Event, HarnessInputMessage};
use tau_shell_interaction::{Context, Reply, Response, RunningCommand, Target};

/// Active execution state shared by the protocol loop and command workers.
pub(crate) struct ActiveUserCommand {
    /// Unaccepted request awaiting the generic lease acknowledgement.
    pub(crate) pending_lease: Option<tau_shell_interaction::Request>,
    /// Immutable request and original authenticated UI owner.
    pub(crate) snapshot: RunningCommand,
    /// Sticky cancellation, including while queued before a worker starts.
    pub(crate) cancelled: Arc<AtomicBool>,
}

/// Bounded process-local registry. Completed IDs remain tombstones until exit.
#[derive(Default)]
pub(crate) struct UserCommandRegistry {
    /// Original owner of every admitted ID; never evicted within a process.
    pub(crate) seen: HashMap<String, tau_proto::ConnectionId>,
    /// Commands still queued or executing.
    pub(crate) active: HashMap<String, ActiveUserCommand>,
    /// Completed commands whose attributed context has not settled yet.
    pub(crate) pending_context: HashMap<String, Context>,
}

/// Converts worker-local output into the extension-owned interaction protocol.
#[derive(Clone)]
pub(crate) struct UserShellOutput {
    /// Original session/agent/request correlation.
    pub(crate) context: Context,
    /// Exact configured instance/process selected by the UI.
    pub(crate) target: Target,
    /// Registry whose active command ends after successful result publication.
    pub(crate) registry: Arc<Mutex<UserCommandRegistry>>,
}

impl UserShellOutput {
    /// Wrap bounded progress without changing its captured correlation.
    pub(crate) fn progress(
        &self,
        progress: tau_proto::ShellCommandProgress,
    ) -> HarnessInputMessage {
        tau_shell_interaction::reply_message(&Reply {
            context: self.context.clone(),
            target: self.target.clone(),
            response: Response::Progress(progress),
        })
    }

    /// Send UI completion first, then independently request attributed context.
    /// Output failure never reschedules the command.
    pub(crate) fn finish(
        &self,
        output: &crate::Output,
        finished: tau_proto::ShellCommandFinished,
        agent_output: Option<tau_proto::ToolOutput>,
    ) -> tau_client::ClientResult<()> {
        if self
            .registry
            .lock()
            .expect("user command registry")
            .active
            .remove(&self.context.request_id)
            .is_none()
        {
            return Ok(());
        }
        output.send_wire_checked(tau_shell_interaction::reply_message(&Reply {
            context: self.context.clone(),
            target: self.target.clone(),
            response: Response::Finished(finished.clone()),
        }))?;
        if finished.include_in_context
            && let Some(agent_id) = self.context.agent_id.clone()
        {
            self.registry
                .lock()
                .expect("user command registry")
                .pending_context
                .insert(self.operation_id(), self.context.clone());
            let body = operator_shell_body(finished, agent_output, self.target.instance.as_str());
            output.send_wire_checked(HarnessInputMessage::emit_with_persist(
                Event::ExtPassiveContextAppendRequest(tau_proto::ExtPassiveContextAppendRequest {
                    kind: tau_proto::PassiveContextKind::UserCommandOutput,
                    inference_activation: true,
                    session_id: self.context.session_id.clone(),
                    agent_id,
                    operation_id: self.operation_id(),
                    body,
                }),
                false,
            ))?;
        } else {
            output.send_wire_checked(Self::release_message(&self.context, self.operation_id()))?;
        }
        Ok(())
    }

    /// Release generic activity only after command and context settlement.
    pub(crate) fn release_message(context: &Context, operation_id: String) -> HarnessInputMessage {
        HarnessInputMessage::emit_with_persist(
            Event::ExtActivityLeaseRequest(tau_proto::ExtActivityLeaseRequest {
                session_id: context.session_id.clone(),
                operation_id,
                action: tau_proto::ActivityLeaseAction::Release,
            }),
            false,
        )
    }

    /// Keep append deduplication independent of extension restarts.
    pub(crate) fn operation_id(&self) -> String {
        format!("{}:{}", self.target.nonce, self.context.request_id)
    }
}

/// Keep process facts and escaped command metadata inside the registered
/// passive envelope.
fn operator_shell_body(
    finished: tau_proto::ShellCommandFinished,
    agent_output: Option<tau_proto::ToolOutput>,
    publisher: &str,
) -> String {
    let output = agent_output.unwrap_or_else(|| {
        let facts = if finished.cancelled {
            tau_proto::ShellProcessFacts::canceled(None, None).expect("pre-execution cancellation")
        } else {
            tau_proto::ShellProcessFacts::start_error()
        };
        tau_proto::ToolOutput::new()
            .body(finished.output)
            .shell_process_facts(facts)
    });
    bounded_operator_body(output, &finished.command, publisher).0
}

/// Use the native final capture, allowing for the actual attributed envelope,
/// timestamp, and closing-delimiter escaping that surround this result.
pub(crate) fn bounded_operator_body(
    output: tau_proto::ToolOutput,
    command: &str,
    publisher: &str,
) -> (String, u64) {
    let mut output = output.custom_header("command", header_preview(command));
    let header_response = |output: &tau_proto::ToolOutput| {
        output
            .clone()
            .body("")
            .into_response()
            .expect("valid operator output")
    };
    let mut headers = header_response(&output);
    let mut header_size = projected_size(&headers.render(), publisher);
    // The path is indivisible. Prefer the whole path to a larger visible body;
    // if even the metadata cannot fit, never advertise a partial filename.
    if header_size + 256 > tau_proto::MAX_TOOL_OUTPUT_FINAL_BYTES
        && let Some(mut retention) = output.retention().cloned()
    {
        retention.saved = Some(tau_proto::SavedArtifact::Unavailable);
        output = output.output_retention(retention);
        headers = header_response(&output);
        header_size = projected_size(&headers.render(), publisher);
    }
    let mut budget = tau_proto::MAX_TOOL_OUTPUT_FINAL_BYTES.saturating_sub(header_size + 2);
    loop {
        let mut sink = tau_proto::BoundedToolOutput::with_limit(budget);
        tau_proto::write_provider_tool_body_text(output.body_text(), &mut sink)
            .expect("bounded body sink");
        let (body, omitted) = sink.finish();
        headers.body = body;
        let rendered = headers.render();
        let size = projected_size(&rendered, publisher);
        if size <= tau_proto::MAX_TOOL_OUTPUT_FINAL_BYTES {
            return (rendered, omitted);
        }
        budget = budget.saturating_sub(size - tau_proto::MAX_TOOL_OUTPUT_FINAL_BYTES);
    }
}

/// Count the same timestamp, source framing, and untrusted-close escaping as
/// the recipient.
fn projected_size(rendered: &str, publisher: &str) -> usize {
    let rendered = tau_proto::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE.escape_body(rendered);
    let family = tau_proto::PassiveContextKind::UserCommandOutput.family();
    let frame = family
        .render_attributed(&[("publisher", publisher.to_owned())], &rendered)
        .expect("registered publisher");
    tau_proto::project_untrusted_context_text(
        &family.with_time(frame, tau_proto::UnixMicros::new(1)),
    )
    .len()
}

/// Bound producer-supplied header previews before escaping and reserving all
/// metadata.
pub(crate) fn header_preview(text: &str) -> String {
    const LIMIT: usize = 256;
    if text.len() <= LIMIT {
        text.to_owned()
    } else {
        format!("{} [truncated]", &text[..text.floor_char_boundary(LIMIT)])
    }
}
