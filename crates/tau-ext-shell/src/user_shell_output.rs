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

    /// Send UI completion first, then independently request passive context.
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
            let body = passive_shell_body(finished, agent_output);
            output.send_wire_checked(HarnessInputMessage::emit_with_persist(
                Event::ExtPassiveContextAppendRequest(tau_proto::ExtPassiveContextAppendRequest {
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
fn passive_shell_body(
    finished: tau_proto::ShellCommandFinished,
    agent_output: Option<tau_proto::ToolOutput>,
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
    let mut response = output
        .custom_header("command", finished.command)
        .into_response()
        .expect("valid operator shell result");
    let body = response.render();
    if body.len() <= tau_proto::PASSIVE_CONTEXT_BODY_LIMIT {
        return body;
    }
    // Escaping can expand a 32 KiB command past the passive append budget.
    let command = &mut response
        .headers
        .iter_mut()
        .find(|h| h.key == "command")
        .expect("command header")
        .value;
    command.truncate(command.floor_char_boundary(1024));
    command.push_str(" [command truncated]");
    let mut body = response.render();
    if body.len() > tau_proto::PASSIVE_CONTEXT_BODY_LIMIT {
        const MARKER: &str = "\n[output truncated]";
        body.truncate(
            body.floor_char_boundary(tau_proto::PASSIVE_CONTEXT_BODY_LIMIT - MARKER.len()),
        );
        body.push_str(MARKER);
    }
    body
}
