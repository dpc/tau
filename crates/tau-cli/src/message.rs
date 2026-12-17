//! Single-delivery shell messaging. Keep the response contract aligned with
//! `tau exec`; the receiving harness owns corrections on the reply address.

use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tau_proto::{
    CliMessageRequest, ExternalAgentMessageRecipient, HarnessInputMessage, HarnessOutputMessage,
    SessionId,
};

use crate::CliError;
use crate::cli_progress::Progress;
use crate::ui_client::UiInputReader;

#[cfg(test)]
mod tests;

const TIMEOUT_BEFORE_SEND: &str = "timed out before sending message";

/// Deliver one message and optionally wait for its single final response.
pub(crate) fn run(
    recipient: String,
    message: Option<String>,
    timeout: Option<Duration>,
    schema: Option<PathBuf>,
) -> Result<(), CliError> {
    // Like exec, charge input preparation and the full response path to one
    // deadline. Unlike exec, expiry only disconnects this client.
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let prepare = move || prepare_request(&recipient, message, timeout.is_some(), schema);
    let (socket_path, request) = if let Some(deadline) = deadline {
        // Input (including stdin) and recipient discovery can block. This
        // worker only prepares the request; it cannot send it after expiry.
        let (tx, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("tau-message-prepare".to_owned())
            .spawn(move || {
                let _ = tx.send(prepare());
            })?;
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => error(TIMEOUT_BEFORE_SEND),
                mpsc::RecvTimeoutError::Disconnected => error("message preparation stopped"),
            })??
    } else {
        prepare()?
    };

    let connection = if let Some(deadline) = deadline {
        crate::ui_client::connect_ui_client_until_with_version(
            &socket_path,
            "tau-message",
            &request.session_id,
            deadline,
        )
    } else {
        crate::ui_client::connect_ui_client_with_version(
            &socket_path,
            "tau-message",
            Some(&request.session_id),
        )
    };
    if deadline_elapsed(deadline) {
        return Err(error(TIMEOUT_BEFORE_SEND));
    }
    let (reader, mut writer, version) = connection?;
    if !version.is_some_and(|version| version >= tau_proto::ProtocolVersion::new(10, 4)) {
        return Err(error(
            "recipient harness does not support tau message (requires protocol 10.4)",
        ));
    }
    if request.response_schema.is_some()
        && !version.is_some_and(|version| version >= tau_proto::ProtocolVersion::new(29, 61))
    {
        return Err(error(
            "recipient harness does not support --require-response-schema (requires protocol 29.61)",
        ));
    }
    let sent =
        crate::ui_client::send_message(&mut writer, &HarnessInputMessage::CliMessage(request));
    if deadline_elapsed(deadline) {
        return Err(timeout_error(false));
    }
    sent.map_err(|err| error(format!("{}: {err}", disconnect_diagnostic(false))))?;
    drop(writer);
    if let Some(message) = finish_response(reader, deadline, Progress::report)? {
        let mut stdout = io::stdout().lock();
        stdout.write_all(message.as_bytes())?;
        stdout.flush()?;
    }
    Ok(())
}

fn finish_response(
    reader: UiInputReader,
    deadline: Option<Instant>,
    report: impl FnMut(Progress) -> Result<(), CliError> + Send + 'static,
) -> Result<Option<String>, CliError> {
    if deadline.is_none() {
        return await_response(reader, deadline, report);
    }
    // The response reader closes the socket before we join the writer.
    let (tx, written) = crate::cli_progress::progress_writer(report)?;
    let result = await_response(reader, deadline, move |progress| {
        let _ = tx.send(progress);
        Ok(())
    });
    let written = written
        .recv()
        .map_err(|_| error("progress writer stopped"))?;
    let value = result?;
    written?;
    Ok(value)
}

fn prepare_request(
    recipient: &str,
    message: Option<String>,
    wait_response: bool,
    schema: Option<PathBuf>,
) -> Result<(PathBuf, CliMessageRequest), CliError> {
    let response_schema = schema
        .map(|path| {
            std::fs::read_to_string(&path).map_err(|err| {
                error(format!(
                    "cannot read response schema {}: {err}",
                    path.display()
                ))
            })
        })
        .transpose()?;
    let message = match message {
        Some(message) => message,
        None => {
            let mut message = String::new();
            std::io::stdin()
                .take(64 * 1024 + 1)
                .read_to_string(&mut message)?;
            message
        }
    };
    if message.len() > 64 * 1024 {
        return Err(error("message exceeds the 64 KiB limit"));
    }
    let (session_id, recipient) = resolve_recipient(recipient)?;
    let harness = tau_harness::runtime_dir::find_harness_for_session(session_id.as_str())
        .map_err(|err| error(err.to_string()))?
        .ok_or_else(|| error("recipient session is not running"))?;
    Ok((
        tau_harness::runtime_dir::socket_path(&harness),
        CliMessageRequest {
            delivery_delay: None,
            session_id,
            recipient,
            message,
            wait_response,
            response_schema,
        },
    ))
}

fn await_response(
    mut reader: UiInputReader,
    deadline: Option<Instant>,
    mut report: impl FnMut(Progress) -> Result<(), CliError>,
) -> Result<Option<String>, CliError> {
    let mut delivered = false;
    let mut corrections = 0;
    loop {
        let result = reader.read_message();
        // Buffered messages, as well as new socket reads, share the cutoff.
        if deadline_elapsed(deadline) {
            return Err(timeout_error(delivered));
        }
        let result = result
            .map_err(|err| error(format!("{}: {err}", disconnect_diagnostic(delivered))))?
            .ok_or_else(|| error(disconnect_diagnostic(delivered)))?;
        match result {
            HarnessOutputMessage::CliMessageResult(tau_proto::CliMessageResult::Delivered {
                ..
            }) => {
                if delivered {
                    return Err(error("duplicate delivery acknowledgement"));
                }
                delivered = true;
                report(Progress::MessageDelivered)?;
                if deadline.is_none() {
                    return Ok(None);
                }
            }
            HarnessOutputMessage::CliMessageResult(
                tau_proto::CliMessageResult::CorrectionRequested { correction },
            ) => {
                if !delivered
                    || correction != corrections + 1
                    || correction > tau_harness::response_schema::MAX_CORRECTIONS
                {
                    return Err(error("unexpected correction notice"));
                }
                corrections = correction;
                report(Progress::CorrectionRequested(correction))?;
            }
            HarnessOutputMessage::CliMessageResult(tau_proto::CliMessageResult::Response {
                message,
            }) => {
                if !delivered || deadline.is_none() {
                    return Err(error("unexpected response before delivery acknowledgement"));
                }
                return Ok(Some(message));
            }
            HarnessOutputMessage::CliMessageResult(tau_proto::CliMessageResult::Rejected {
                reason,
            }) => {
                return Err(error(format!("message rejected: {reason}")));
            }
            HarnessOutputMessage::CliMessageResult(
                tau_proto::CliMessageResult::ResponseFailed { reason },
            ) => return Err(error(reason)),
            HarnessOutputMessage::Disconnect(_) => {
                return Err(error(disconnect_diagnostic(delivered)));
            }
            _ => {}
        }
    }
}

fn deadline_elapsed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

fn timeout_error(delivered: bool) -> CliError {
    error(if delivered {
        "timed out waiting for final response; delivered recipient work was not cancelled"
    } else {
        "timed out waiting for delivery acknowledgement; delivery is uncertain; no retry was attempted"
    })
}

fn error(message: impl Into<String>) -> CliError {
    CliError::Participant(message.into())
}

fn disconnect_diagnostic(delivered: bool) -> &'static str {
    if delivered {
        "caller disconnected before final response; delivered recipient work was not cancelled"
    } else {
        "connection ended before delivery acknowledgement; delivery is uncertain; no retry was attempted"
    }
}

fn resolve_recipient(raw: &str) -> Result<(SessionId, ExternalAgentMessageRecipient), CliError> {
    if raw == "user" {
        return Err(error("unsupported message recipient: `user`"));
    }
    let address = raw.strip_prefix('&').unwrap_or(raw);
    if let Some((session, agent)) = address.split_once('/') {
        let session = SessionId::parse(session).map_err(|err| error(err.to_string()))?;
        let agent = tau_proto::AgentId::parse(agent.strip_prefix('@').unwrap_or(agent))
            .map_err(|err| error(err.to_string()))?;
        return Ok((session, ExternalAgentMessageRecipient::Exact(agent)));
    }
    if raw.starts_with('&') {
        return Ok((
            SessionId::parse(address).map_err(|err| error(err.to_string()))?,
            ExternalAgentMessageRecipient::BareEntrypoint,
        ));
    }
    let agent = tau_proto::AgentId::parse(raw).map_err(|err| error(err.to_string()))?;
    // Inside a harness-launched shell, local addressing retains its session
    // meaning. Outside one, discover a unique live owner rather than guessing.
    if let Some(session) = std::env::var_os("TAU_SESSION_ID") {
        let session = session
            .into_string()
            .map_err(|_| error("TAU_SESSION_ID is not UTF-8"))?;
        return Ok((
            SessionId::parse(&session).map_err(|err| error(err.to_string()))?,
            ExternalAgentMessageRecipient::Exact(agent),
        ));
    }
    let mut owners = Vec::new();
    for session in tau_harness::runtime_dir::list_running_sessions()? {
        let Some(harness) =
            tau_harness::runtime_dir::find_harness_for_session(session.session_id.as_str())
                .map_err(|err| error(err.to_string()))?
        else {
            return Err(error(
                "session disappeared during recipient lookup; use an exact session address",
            ));
        };
        let agents = crate::list_agents::request_at_socket(
            &tau_harness::runtime_dir::socket_path(&harness),
            &session.session_id,
            tau_proto::SessionAgentListScope::Current,
        )?;
        if agents.iter().any(|entry| {
            entry.agent_id == agent
                && matches!(
                    entry.lifecycle,
                    tau_proto::SessionAgentLifecycle::Live { .. }
                )
        }) {
            owners.push(session.session_id);
        }
    }
    let session = unique_owner(owners)?;
    Ok((session, ExternalAgentMessageRecipient::Exact(agent)))
}

fn unique_owner(mut owners: Vec<SessionId>) -> Result<SessionId, CliError> {
    if owners.len() != 1 {
        return Err(error(
            "agent recipient is unavailable or ambiguous; use [&]session-id/[@]agent-id",
        ));
    }
    Ok(owners.remove(0))
}
