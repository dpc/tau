//! One-shot stdin prompt client.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, IsTerminal, Read, Write};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time as path_std_time;
use std::time::Duration;

use tau_harness::SessionLaunchStatus;
use tau_proto::{
    AgentPromptTerminated, ContentPart, ContextItem, ContextRole, Event, EventName, EventSelector,
    HarnessInputMessage, HarnessOutputMessage, ProviderResponseFinished, ProviderResponseTextDelta,
    ProviderResponseUpdated, UiCreateAgentOutcome,
};

use crate::cli_progress::Progress;
use crate::daemon::{
    DaemonCliOverrides, DaemonHandle, InitialUiStdio, daemon_output_for_session, resolve_daemon,
    storage_mode_from_ephemeral,
};
use crate::exec::response_schema::ResponseSchema;
use crate::exec::{ExecControl, ExecError};
use crate::terminal_text::sanitize_terminal_body;
use crate::ui_prompt::{
    CreateUserAgentPromptOptions, DEFAULT_AGENT_ROLE, PromptCommandHandling,
    create_user_agent_prompt,
};
use crate::{CliError, PromptStdinError};

const CREATE_AGENT_ADMISSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Read a single user prompt from stdin, submit it to a daemon, print the final
/// reasoning snapshots and answer, then exit.
pub(crate) fn run_prompt_stdin(
    session_id: &tau_proto::SessionId,
    attach: bool,
    session_status: SessionLaunchStatus,
    startup_role: Option<&str>,
    cli_overrides: DaemonCliOverrides<'_>,
    ephemeral: bool,
) -> Result<(), CliError> {
    let stdout_policy = OutputPolicy::from_terminal(io::stdout().is_terminal());
    let stderr_policy = OutputPolicy::from_terminal(io::stderr().is_terminal());
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt)?;
    if prompt.is_empty() {
        return Ok(());
    }
    print_prompt_stdin_headers(
        &mut io::stderr().lock(),
        session_id.as_str(),
        startup_role,
        stderr_policy,
    );

    let daemon_output = if attach {
        None
    } else {
        Some(daemon_output_for_session(
            session_id.as_str(),
            storage_mode_from_ephemeral(ephemeral),
            session_status,
        )?)
    };
    let mut daemon = resolve_daemon(
        attach,
        session_id.as_str(),
        session_status,
        daemon_output,
        startup_role,
        cli_overrides,
        storage_mode_from_ephemeral(ephemeral),
    )?;
    let (mut reader, mut writer) = connect_prompt_stdin_client(&mut daemon, session_id)?;
    let result = (|| {
        let role = prompt_stdin_role(startup_role);
        let submitted =
            submit_after_subscription(&mut reader, &mut writer, session_id, role, prompt)?;
        let (messages, mut output) = admit_prompt(reader, submitted, None)?;
        read_one_shot_result(&messages, &mut output)?;
        output.write(stdout_policy, stderr_policy)?;
        Ok(())
    })();

    disconnect_prompt_stdin_client(&mut writer);
    drop(writer);
    drop(daemon);

    result.map_err(|error| sanitize_prompt_stdin_error(error, stderr_policy))
}

/// Drive a private UI through its literal prompt and request canonical
/// shutdown.
pub(crate) fn run_exec(
    initial_ui: InitialUiStdio,
    session_id: &tau_proto::SessionId,
    startup_role: Option<&str>,
    prompt: String,
    schema: Option<&ResponseSchema>,
    control: &ExecControl,
    agent_id: &OnceLock<tau_proto::AgentId>,
) -> (Result<String, CliError>, bool) {
    let (mut reader, mut writer) = match (|| {
        crate::ui_client::connect_initial_ui(
            initial_ui,
            "tau-exec",
            Some(session_id),
            control
                .remaining()?
                .min(crate::ui_client::UI_SESSION_ADMISSION_TIMEOUT),
        )
        .map_err(CliError::from)
    })() {
        Ok(io) => io,
        Err(error) => return (Err(error), false),
    };
    let result = (|| {
        subscribe_to_prompt_stdin_events(&mut writer, true)?;
        let mut selected_role = None;
        crate::ui_client::wait_for_subscription_observing(
            &mut reader,
            Some(session_id),
            |message| {
                if let HarnessOutputMessage::Deliver(delivery) = message
                    && let Event::HarnessRoleSelected(selected) = delivery.event()
                {
                    selected_role = Some(selected.role.clone());
                }
            },
        )
        .map_err(|error| CliError::Exec(ExecError::Disconnected(error.to_string())))?;
        control.remaining()?;
        let role = startup_role.or(selected_role.as_deref()).ok_or_else(|| {
            CliError::Participant("harness did not announce a startup role".to_owned())
        })?;
        let submitted = submit_prompt(&mut writer, session_id, role, prompt, schema)?;
        let (messages, mut output) = admit_prompt(reader, submitted, Some(control))?;
        let root = output.agent_id.clone().expect("admitted agent");
        let _ = agent_id.set(root.clone());
        if let Some(tx) = &control.notices {
            let _ = tx.send(Progress::PromptAccepted);
        }
        let mut corrections = 0;
        loop {
            output.settlement = Some(Settlement::new(
                session_id.clone(),
                control.progress.clone(),
            ));
            let answer = settled_answer(&messages, output, control)?;
            let correction = schema
                .map(|schema| schema.correction(&answer, corrections))
                .transpose();
            control.remaining()?;
            let Some(text) = correction?.flatten() else {
                return Ok(answer);
            };
            corrections += 1;
            *crate::locked(&control.progress) = None;
            output = submit_correction(&mut writer, session_id, &root, corrections, text, schema)?;
            if let Some(tx) = &control.notices {
                let _ = tx.send(Progress::CorrectionRequested(corrections));
            }
        }
    })();
    let requested = crate::ui_client::send_message(
        &mut writer,
        &HarnessInputMessage::UiShutdownRequest(tau_proto::UiShutdownRequest {}),
    )
    .is_ok();
    (result, requested)
}

fn settled_answer(
    messages: &PromptStdinMessages,
    mut output: OneShotOutput,
    control: &ExecControl,
) -> Result<String, CliError> {
    loop {
        let Some(message) = control.receive(messages)?.map_err(io::Error::other)? else {
            return Err(CliError::Exec(ExecError::Disconnected(
                "daemon disconnected".to_owned(),
            )));
        };
        if handle_prompt_stdin_message(message, &mut output)? {
            control.remaining()?;
            return Ok(output.final_response.unwrap_or_default());
        }
    }
}

// Reuse only the admitted identity and transport. Retry, stream, prompt and
// outer-turn correlation all belong to the preceding settled turn.
fn submit_correction(
    writer: &mut OneShotWriter,
    session_id: &tau_proto::SessionId,
    root: &tau_proto::AgentId,
    number: u8,
    text: String,
    schema: Option<&ResponseSchema>,
) -> Result<OneShotOutput, CliError> {
    let ctx_id = format!("exec-correction-{}-{number}", std::process::id());
    let prompt = tau_proto::UiPromptSubmitted {
        response_schema: schema.map(|s| s.hint.clone()),
        session_id: session_id.clone(),
        agent_id: root.clone(),
        ctx_id: Some(ctx_id.clone()),
        delivery_delay: Some(tau_proto::UiPromptDelivery::Policy(
            tau_proto::UiPromptActivationPolicy::WhenQuiescent,
        )),
        literal: true,
        text,
        message_class: tau_proto::PromptMessageClass::User,
        originator: tau_proto::PromptOriginator::User,
    };
    send_literal_prompt(writer, Event::UiPromptSubmitted(prompt))?;
    Ok(OneShotOutput {
        agent_id: Some(root.clone()),
        ctx_id: Some(ctx_id),
        ..OneShotOutput::default()
    })
}

fn admit_prompt(
    reader: OneShotReader,
    submitted: SubmittedPrompt,
    control: Option<&ExecControl>,
) -> Result<(PromptStdinMessages, OneShotOutput), CliError> {
    let messages = spawn_prompt_stdin_reader(reader);
    let admission = wait_for_create_agent_admission(
        &messages,
        &submitted.request_id,
        &submitted.ctx_id,
        control,
    )?;
    Ok((
        messages,
        OneShotOutput {
            request_id: Some(submitted.request_id),
            agent_id: Some(admission.agent_id),
            ctx_id: Some(submitted.ctx_id),
            initial_prompt_index: admission.initial_prompt_index,
            ..OneShotOutput::default()
        },
    ))
}

type OneShotReader = crate::ui_client::UiInputReader;
type OneShotWriter = crate::ui_client::UiOutputWriter;

fn print_prompt_stdin_headers(
    stderr: &mut impl Write,
    session_id: &str,
    startup_role: Option<&str>,
    stderr_policy: OutputPolicy,
) {
    write_prompt_stdin_headers(stderr, session_id, startup_role, stderr_policy)
        .expect("failed to print prompt-stdin headers");
}

/// Write fixed one-shot headers with only the dynamic role under sink policy.
fn write_prompt_stdin_headers(
    stderr: &mut impl Write,
    session_id: &str,
    startup_role: Option<&str>,
    stderr_policy: OutputPolicy,
) -> io::Result<()> {
    writeln!(stderr, "session_id: {session_id}")?;
    writeln!(
        stderr,
        "role: {}",
        stderr_policy.dynamic_text(prompt_stdin_role(startup_role))
    )
}

fn prompt_stdin_role(startup_role: Option<&str>) -> &str {
    startup_role.unwrap_or(DEFAULT_AGENT_ROLE)
}

fn connect_prompt_stdin_client(
    daemon: &mut DaemonHandle,
    session_id: &tau_proto::SessionId,
) -> io::Result<(OneShotReader, OneShotWriter)> {
    let (reader, mut writer) =
        crate::ui_client::connect_daemon_ui_client(daemon, "tau-prompt-stdin", Some(session_id))?;
    subscribe_to_prompt_stdin_events(&mut writer, false)?;
    Ok((reader, writer))
}

fn subscribe_to_prompt_stdin_events(writer: &mut OneShotWriter, exec: bool) -> io::Result<()> {
    let mut selectors = vec![
        EventSelector::Exact(EventName::PROVIDER_RESPONSE_UPDATED),
        EventSelector::Exact(EventName::PROVIDER_RESPONSE_FINISHED),
        EventSelector::Exact(EventName::AGENT_EXEC_FINAL),
        EventSelector::Exact(EventName::AGENT_PROMPT_STARTED),
        EventSelector::Exact(EventName::AGENT_PROMPT_TERMINATED),
        EventSelector::Exact(EventName::AGENT_PROMPT_FAILED),
        EventSelector::Exact(EventName::AGENT_PROMPT_CREATED),
        EventSelector::Exact(EventName::UI_CREATE_AGENT_RESULT),
    ];
    if exec {
        selectors.extend([
            EventSelector::Exact(EventName::HARNESS_ROLE_SELECTED),
            EventSelector::Exact(EventName::PROVIDER_ATTEMPT_FAILED),
            EventSelector::Exact(EventName::AGENT_OUTER_TURN_FINISHED),
        ]);
    }
    crate::ui_client::subscribe(writer, selectors)
}
/// Admits the subscription before sending the sole paid-work request. Responses
/// remain buffered for the reader thread started immediately after submission.
fn submit_after_subscription(
    reader: &mut OneShotReader,
    writer: &mut OneShotWriter,
    session_id: &tau_proto::SessionId,
    role: &str,
    prompt: String,
) -> io::Result<SubmittedPrompt> {
    crate::ui_client::wait_for_subscription(reader, Some(session_id))?;
    submit_prompt(writer, session_id, role, prompt, None)
}

fn submit_prompt(
    writer: &mut OneShotWriter,
    session_id: &tau_proto::SessionId,
    role: &str,
    prompt: String,
    schema: Option<&ResponseSchema>,
) -> io::Result<SubmittedPrompt> {
    let mut request = create_user_agent_prompt(
        session_id,
        role,
        prompt,
        CreateUserAgentPromptOptions {
            command_handling: PromptCommandHandling::LiteralEscape,
            ..CreateUserAgentPromptOptions::default()
        },
    );
    request.response_schema = schema.map(|s| s.hint.clone());
    let request_id = request.request_id.clone();
    let ctx_id = request
        .ctx_id
        .clone()
        .expect("initial user prompt has a correlation id");
    send_literal_prompt(writer, Event::UiCreateAgent(request))?;
    Ok(SubmittedPrompt { request_id, ctx_id })
}

// Schema instructions are already in the literal prompt. If duplicating the
// schema would exceed transport limits, retain just the validated CLI contract.
fn send_literal_prompt(writer: &mut OneShotWriter, event: Event) -> io::Result<()> {
    let mut message = HarnessInputMessage::emit(event);
    if let HarnessInputMessage::Emit(emit) = &mut message {
        let hinted = matches!(emit.event.as_ref(), Event::UiCreateAgent(req) if req.response_schema.is_some())
            || matches!(emit.event.as_ref(), Event::UiPromptSubmitted(req) if req.response_schema.is_some());
        if hinted
            && tau_proto::PeerOutputWriter::new(io::sink())
                .write_message_with_size(&message)
                .map_err(io::Error::other)?
                .get()
                > tau_proto::MAX_PROTOCOL_MESSAGE_BYTES
            && let HarnessInputMessage::Emit(emit) = &mut message
        {
            match emit.event.as_mut() {
                Event::UiCreateAgent(req) => req.response_schema = None,
                Event::UiPromptSubmitted(req) => req.response_schema = None,
                _ => unreachable!(),
            }
        }
    }
    crate::ui_client::send_message(writer, &message)
}

/// Correlation identities stamped on one submitted stdin prompt.
struct SubmittedPrompt {
    /// Admission-only create request identity.
    request_id: String,
    /// Materialized prompt/provider-chain identity.
    ctx_id: String,
}

type PromptStdinMessages =
    mpsc::Receiver<Result<Option<HarnessOutputMessage>, tau_proto::DecodeError>>;

fn spawn_prompt_stdin_reader(mut reader: OneShotReader) -> PromptStdinMessages {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        loop {
            let message = reader.read_message();
            let done = !matches!(message, Ok(Some(_)));
            if tx.send(message).is_err() || done {
                break;
            }
        }
    });
    rx
}

fn wait_for_create_agent_admission(
    messages: &PromptStdinMessages,
    request_id: &str,
    ctx_id: &str,
    control: Option<&ExecControl>,
) -> Result<CreateAgentAdmission, CliError> {
    wait_for_create_agent_admission_inner(
        messages,
        request_id,
        ctx_id,
        path_std_time::Instant::now() + CREATE_AGENT_ADMISSION_TIMEOUT,
        control,
    )
}

#[cfg(test)]
fn wait_for_create_agent_admission_until(
    messages: &PromptStdinMessages,
    request_id: &str,
    ctx_id: &str,
    deadline: std::time::Instant,
) -> Result<CreateAgentAdmission, CliError> {
    wait_for_create_agent_admission_inner(messages, request_id, ctx_id, deadline, None)
}

fn wait_for_create_agent_admission_inner(
    messages: &PromptStdinMessages,
    request_id: &str,
    ctx_id: &str,
    deadline: std::time::Instant,
    control: Option<&ExecControl>,
) -> Result<CreateAgentAdmission, CliError> {
    let mut initial_prompt = None;
    loop {
        let remaining = deadline.saturating_duration_since(path_std_time::Instant::now());
        if remaining.is_zero() {
            return Err(CliError::PromptStdin(PromptStdinError::AdmissionTimeout {
                timeout: CREATE_AGENT_ADMISSION_TIMEOUT,
            }));
        }
        let wait = if let Some(control) = control {
            remaining
                .min(control.remaining()?)
                .min(Duration::from_millis(25))
        } else {
            remaining
        };
        let message = match messages.recv_timeout(wait) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(disconnected(
                    control.is_some(),
                    "daemon disconnected".to_owned(),
                ));
            }
        };
        let Some(message) = message.map_err(io::Error::other)? else {
            return Err(disconnected(
                control.is_some(),
                "daemon disconnected".to_owned(),
            ));
        };
        match message {
            HarnessOutputMessage::Deliver(delivery) => match delivery.into_event() {
                Event::AgentPromptCreated(prompt) if prompt.ctx_id.as_deref() == Some(ctx_id) => {
                    if initial_prompt.is_none()
                        && let Some(index) = parse_agent_prompt_index(&prompt.agent_prompt_id)
                    {
                        initial_prompt = Some((prompt.agent_id, index));
                    }
                }
                Event::UiCreateAgentResult(result) if result.request_id == request_id => {
                    return match result.outcome {
                        UiCreateAgentOutcome::Created { agent_id, .. } => {
                            let initial_prompt_index = initial_prompt
                                .filter(|(prompt_agent_id, _)| prompt_agent_id == &agent_id)
                                .map(|(_, index)| index);
                            Ok(CreateAgentAdmission {
                                agent_id,
                                initial_prompt_index,
                            })
                        }
                        UiCreateAgentOutcome::Rejected {
                            reason, message, ..
                        } => Err(CliError::PromptStdin(PromptStdinError::Rejected {
                            reason,
                            message,
                        })),
                    };
                }
                _ => {}
            },
            HarnessOutputMessage::Disconnect(disconnect) => {
                return Err(disconnected(
                    control.is_some(),
                    disconnect
                        .reason
                        .unwrap_or_else(|| "daemon disconnected".to_owned()),
                ));
            }
            _ => {}
        }
    }
}

fn disconnected(exec: bool, message: String) -> CliError {
    if exec {
        CliError::Exec(ExecError::Disconnected(message))
    } else {
        CliError::Participant(message)
    }
}

#[derive(Debug)]
/// Accepted create identity retained across the provider-response phase.
struct CreateAgentAdmission {
    /// Agent that exclusively owns accepted one-shot output.
    agent_id: tau_proto::AgentId,
    /// First correlated prompt counter, when materialized before admission.
    initial_prompt_index: Option<u64>,
}

fn read_one_shot_result(
    messages: &PromptStdinMessages,
    output: &mut OneShotOutput,
) -> Result<(), CliError> {
    loop {
        let message = messages
            .recv()
            .map_err(|_| CliError::Participant("daemon disconnected".to_owned()))?;
        let Some(message) = message.map_err(io::Error::other)? else {
            return Err(CliError::Participant("daemon disconnected".to_owned()));
        };
        if handle_prompt_stdin_message(message, output)? {
            return Ok(());
        }
    }
}

fn handle_prompt_stdin_message(
    message: HarnessOutputMessage,
    output: &mut OneShotOutput,
) -> Result<bool, CliError> {
    match message {
        HarnessOutputMessage::Deliver(delivery) => match delivery.into_event() {
            Event::ProviderResponseUpdated(update) => {
                output.capture_update(&update);
                Ok(false)
            }
            Event::ProviderAttemptFailed(failed) => {
                if let Some(state) = &mut output.settlement
                    && output.agent_id.as_ref() == Some(&failed.agent_id)
                    && output.prompt_id.as_ref() == Some(&failed.agent_prompt_id)
                {
                    state.observe_failure(failed.retry);
                }
                Ok(false)
            }
            Event::ProviderResponseFinished(finished) => {
                if let Some(state) = &mut output.settlement
                    && output.agent_id.as_ref() == Some(&finished.agent_id)
                    && output.prompt_id.as_ref() == Some(&finished.agent_prompt_id)
                {
                    state.retry = None;
                    *crate::locked(&state.progress) = None;
                }
                if output.settlement.is_some() && finished.recovery_disposition.plans_compaction() {
                    // The harness owns recovery; this failed inference is not
                    // the outcome of its still-active outer turn.
                    return Ok(false);
                }
                if let Some(message) = output.finished_failure(&finished) {
                    Err(CliError::PromptStdin(PromptStdinError::ExecutionFailed {
                        message,
                    }))
                } else {
                    if output.owns_finished(&finished)
                        && matches!(
                            finished.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
                        )
                        && let Some(message) =
                            crate::output_length::chat_reasoning_length_message(&finished)
                    {
                        let _ = writeln!(io::stderr().lock(), "{message}");
                    }
                    let terminal = output.capture_finished(&finished);
                    if let Some(settlement) = &mut output.settlement {
                        settlement.terminal_received |= terminal;
                        Ok(false)
                    } else {
                        Ok(terminal)
                    }
                }
            }
            Event::AgentExecFinal(answer)
                if output.agent_id.as_ref() == Some(&answer.agent_id)
                    && output.prompt_id.as_ref() == Some(&answer.agent_prompt_id)
                    && output.outer_turn_id.as_ref() == Some(&answer.outer_turn_id) =>
            {
                output.final_response = Some(answer.text);
                if let Some(settlement) = &mut output.settlement {
                    settlement.terminal_received = true;
                    Ok(false)
                } else {
                    Ok(true)
                }
            }
            Event::AgentPromptStarted(started) => {
                output.observe_start(started);
                Ok(false)
            }
            Event::AgentOuterTurnFinished(finished)
                if output.agent_id.as_ref() == Some(&finished.agent_id)
                    && output.outer_turn_id.as_ref() == Some(&finished.outer_turn_id)
                    && output
                        .settlement
                        .as_ref()
                        .is_some_and(|state| state.session_id == finished.session_id) =>
            {
                if output
                    .settlement
                    .as_ref()
                    .is_some_and(|state| state.terminal_received)
                {
                    Ok(true)
                } else {
                    Err(CliError::Exec(ExecError::MissingResult))
                }
            }
            Event::AgentPromptCreated(prompt)
                if output.initial_prompt_index.is_none()
                    && output.agent_id.as_ref() == Some(&prompt.agent_id)
                    && output.ctx_id.as_deref() == prompt.ctx_id.as_deref() =>
            {
                output.initial_prompt_index = parse_agent_prompt_index(&prompt.agent_prompt_id);
                Ok(false)
            }
            Event::AgentPromptTerminated(terminated)
                if output
                    .agent_id
                    .as_ref()
                    .is_none_or(|agent_id| agent_id == &terminated.agent_id) =>
            {
                if output.prompt_is_in_owned_chain(&terminated.agent_prompt_id) {
                    if output.settlement.is_some() && terminated.originator.is_user() {
                        Err(CliError::Exec(ExecError::Canceled(
                            terminated_reason(&terminated).to_owned(),
                        )))
                    } else {
                        handle_prompt_terminated(&terminated)
                    }
                } else {
                    Ok(false)
                }
            }
            Event::AgentPromptTerminated(_) => Ok(false),
            // Follow-up prompts have no create request or AgentPromptFailed.
            // Only the private exec UI can receive this direct rejection.
            Event::HarnessNotice(notice)
                if output.settlement.is_some()
                    && output.request_id.is_none()
                    && notice.kind == tau_proto::notice_kind::UI_COMMAND_ERROR
                    && notice.purpose == tau_proto::NoticePurpose::Response =>
            {
                Err(CliError::Exec(ExecError::CorrectionRejected(
                    notice.message,
                )))
            }
            Event::AgentPromptFailed(failed)
                if output.request_id.as_deref() == Some(failed.request_id.as_str())
                    && output.agent_id.as_ref() == Some(&failed.agent_id)
                    && output.ctx_id.as_deref() == Some(failed.ctx_id.as_str()) =>
            {
                Err(CliError::PromptStdin(PromptStdinError::PromptFailed {
                    stage: failed.stage,
                    message: failed.message,
                }))
            }
            Event::AgentPromptFailed(_) => Ok(false),
            _ => Ok(false),
        },
        HarnessOutputMessage::Disconnect(disconnect) => Err(disconnected(
            output.settlement.is_some(),
            disconnect
                .reason
                .unwrap_or_else(|| "daemon disconnected".to_owned()),
        )),
        _ => Ok(false),
    }
}

/// Tracks exec's deadline evidence and waits for the owned turn to settle.
struct Settlement {
    /// Session bound during the exact UI handshake.
    session_id: tau_proto::SessionId,
    /// The current turn produced a successful final answer.
    terminal_received: bool,
    /// Retry evidence applies only to its exact successor, not later tool
    /// turns.
    retry: Option<tau_proto::ProviderRetryPlan>,
    /// Sanitized timeout detail shared with the deadline owner.
    progress: Arc<Mutex<Option<String>>>,
}

impl Settlement {
    fn new(session_id: tau_proto::SessionId, progress: Arc<Mutex<Option<String>>>) -> Self {
        Self {
            session_id,
            terminal_received: false,
            retry: None,
            progress,
        }
    }

    fn observe_start(&mut self, prompt_id: &tau_proto::AgentPromptId) {
        // Materialization does not prove receipt by an upstream server.
        let detail = match self.retry.take() {
            Some(plan) if &plan.successor_agent_prompt_id == prompt_id => {
                format!("{}; retry in progress", retry_detail(&plan))
            }
            _ => "inference pending; no failed attempt observed".to_owned(),
        };
        *crate::locked(&self.progress) = Some(detail);
        self.terminal_received = false;
    }

    fn observe_failure(&mut self, plan: tau_proto::ProviderRetryPlan) {
        let detail = format!(
            "{}; retry pending; initial backoff: {} ms",
            retry_detail(&plan),
            plan.delay_millis
        );
        *crate::locked(&self.progress) = Some(detail);
        self.retry = Some(plan);
    }
}

// Use only canonical retry facts. Free-form error text may carry private data.
fn retry_detail(plan: &tau_proto::ProviderRetryPlan) -> String {
    use tau_proto::ProviderRetryCategory as Category;
    let category = match plan.category {
        Category::Transport => "transport",
        Category::Overload => "overload",
        Category::Throttle => "throttle",
        Category::UsageWindow => "usage window",
        Category::Account => "account",
        Category::Auth => "auth",
        Category::Unknown => "unknown",
    };
    format!(
        "failed provider attempts: {}; last failure: {category}",
        plan.failed_attempts
    )
}

fn handle_prompt_terminated(terminated: &AgentPromptTerminated) -> Result<bool, CliError> {
    if terminated.originator.is_user() {
        return Err(CliError::Participant(format!(
            "prompt terminated: {}",
            terminated_reason(terminated)
        )));
    }
    Ok(false)
}

fn disconnect_prompt_stdin_client(writer: &mut OneShotWriter) {
    let _ = crate::ui_client::send_message(
        writer,
        &HarnessInputMessage::Disconnect(tau_proto::Disconnect {
            reason: Some("prompt-stdin done".to_owned()),
        }),
    );
}

#[derive(Default)]
/// Output and identity state for one admitted stdin invocation.
struct OneShotOutput {
    /// When present, require the exact durable outer turn to finish.
    settlement: Option<Settlement>,
    /// Create request that introduced this initial prompt.
    request_id: Option<String>,
    /// Agent returned by the correlated create result.
    agent_id: Option<tau_proto::AgentId>,
    /// Distinct correlation id copied through prompt materialization.
    ctx_id: Option<String>,
    /// Lowest prompt counter belonging to this invocation's provider chain.
    initial_prompt_index: Option<u64>,
    /// Durable outer turn from the first inference with the submitted context
    /// ID.
    outer_turn_id: Option<tau_proto::AgentOuterTurnId>,
    /// Current inference belonging to that turn.
    prompt_id: Option<tau_proto::AgentPromptId>,
    /// Streaming reasoning accumulated by provider prompt id.
    thinking_by_prompt: HashMap<tau_proto::AgentPromptId, String>,
    /// Streaming assistant text accumulated by provider prompt id.
    response_by_prompt: HashMap<tau_proto::AgentPromptId, String>,
    /// Completed reasoning blocks in provider-chain order.
    thinking_blocks: Vec<String>,
    /// Final assistant answer for stdout.
    final_response: Option<String>,
}

impl OneShotOutput {
    /// Bind both one-shot modes to the submitted turn and track its exact
    /// successor prompt across tool calls, retries, and recovery.
    fn observe_start(&mut self, started: tau_proto::AgentPromptStarted) {
        if self.agent_id.as_ref() != Some(&started.agent_id)
            || self
                .settlement
                .as_ref()
                .is_some_and(|state| started.session_id != state.session_id)
        {
            return;
        }
        let Some(outer_turn_id) = started.outer_turn_id else {
            return;
        };
        if self.outer_turn_id.is_none() && started.ctx_id == self.ctx_id {
            self.outer_turn_id = Some(outer_turn_id.clone());
        }
        if self.outer_turn_id.as_ref() == Some(&outer_turn_id) {
            if let Some(state) = &mut self.settlement {
                state.observe_start(&started.agent_prompt_id);
            }
            self.prompt_id = Some(started.agent_prompt_id);
        }
    }

    fn capture_update(&mut self, update: &ProviderResponseUpdated) {
        if !update.originator.is_user()
            || self
                .agent_id
                .as_ref()
                .is_some_and(|agent_id| agent_id != &update.agent_id)
            || !self.prompt_is_in_owned_chain(&update.agent_prompt_id)
        {
            return;
        }
        if update
            .status
            .as_ref()
            .is_some_and(|status| status.clear_response)
        {
            self.thinking_by_prompt.remove(&update.agent_prompt_id);
            self.response_by_prompt.remove(&update.agent_prompt_id);
        }
        let thinking = reasoning_text_from_update(update);
        if let Some(thinking) = thinking.filter(|thinking| !thinking.is_empty()) {
            self.thinking_by_prompt
                .entry(update.agent_prompt_id.clone())
                .or_default()
                .push_str(&thinking);
        }
        let text = assistant_text_from_update(update).unwrap_or_default();
        if !text.is_empty() {
            self.response_by_prompt
                .entry(update.agent_prompt_id.clone())
                .or_default()
                .push_str(&text);
        }
    }

    fn finished_failure(&self, finished: &ProviderResponseFinished) -> Option<String> {
        if !self.owns_finished(finished) {
            return None;
        }
        if matches!(
            finished.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
        ) {
            return None;
        }
        let failed = matches!(
            finished.stop_reason,
            tau_proto::ProviderStopReason::Length
                | tau_proto::ProviderStopReason::Error
                | tau_proto::ProviderStopReason::RepetitionDetected
        ) || finished.failure_kind.is_some()
            || finished.error.is_some();
        failed.then(|| {
            finished.error.clone().unwrap_or_else(|| {
                if finished.stop_reason == tau_proto::ProviderStopReason::Length {
                    if let Some(message) =
                        crate::output_length::chat_reasoning_length_message(finished)
                    {
                        return message;
                    }
                    if finished
                        .output_items
                        .iter()
                        .any(|item| matches!(item, ContextItem::ToolCall(_)))
                    {
                        return "Model reached its output-token limit while producing a tool call. The incomplete call was not executed.".to_owned();
                    }
                    if assistant_text_from_output_items(&finished.output_items).is_some() {
                        return "Model reached its output-token limit before completing the turn. The displayed response may be incomplete.".to_owned();
                    }
                    return "Model reached its output-token limit before completing the turn. No assistant answer or executable tool call was produced.".to_owned();
                }
                finished.failure_kind.map_or_else(
                    || format!("provider stopped with {:?}", finished.stop_reason),
                    |kind| format!("provider failure: {}", kind.as_str()),
                )
            })
        })
    }

    fn owns_finished(&self, finished: &ProviderResponseFinished) -> bool {
        finished.originator.is_user()
            && self
                .agent_id
                .as_ref()
                .is_none_or(|agent_id| agent_id == &finished.agent_id)
            && self.prompt_is_in_owned_chain(&finished.agent_prompt_id)
    }

    fn capture_finished(&mut self, finished: &ProviderResponseFinished) -> bool {
        if !self.owns_finished(finished) {
            return false;
        }
        if let Some(thinking) = reasoning_text_from_output_items(&finished.output_items)
            .or_else(|| self.thinking_by_prompt.remove(&finished.agent_prompt_id))
        {
            self.thinking_blocks.push(thinking);
        }
        if matches!(
            finished.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
        ) {
            return false;
        }
        if finished.stop_reason.requests_tool_calls()
            || finished.stop_reason == tau_proto::ProviderStopReason::Continue
            || finished.final_status_disposition == tau_proto::FinalStatusDisposition::Challenged
        {
            return false;
        }
        self.final_response =
            assistant_text_from_output_items(&finished.output_items).or_else(|| {
                finished
                    .output_items
                    .is_empty()
                    .then(|| self.response_by_prompt.remove(&finished.agent_prompt_id))
                    .flatten()
            });
        true
    }

    fn prompt_is_in_owned_chain(&self, prompt_id: &tau_proto::AgentPromptId) -> bool {
        if self.settlement.is_some() {
            return self.prompt_id.as_ref() == Some(prompt_id);
        }
        self.ctx_id.is_none()
            || self.initial_prompt_index.is_some_and(|initial| {
                parse_agent_prompt_index(prompt_id).is_some_and(|current| initial <= current)
            })
    }

    fn write(&self, stdout_policy: OutputPolicy, stderr_policy: OutputPolicy) -> io::Result<()> {
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        self.write_to(&mut stdout, stdout_policy, &mut stderr, stderr_policy)
    }

    fn write_to(
        &self,
        stdout: &mut impl Write,
        stdout_policy: OutputPolicy,
        stderr: &mut impl Write,
        stderr_policy: OutputPolicy,
    ) -> io::Result<()> {
        let mut wrote_thinking = false;
        for thinking in &self.thinking_blocks {
            write_text_block(stderr, stderr_policy, &mut wrote_thinking, thinking)?;
        }
        if wrote_thinking {
            stderr.write_all(b"\n")?;
        }

        let mut wrote_response = false;
        if let Some(response) = self.final_response.as_deref() {
            write_text_block(stdout, stdout_policy, &mut wrote_response, response)?;
        }
        if wrote_response {
            stdout.write_all(b"\n")?;
        }
        stderr.flush()?;
        stdout.flush()
    }
}

/// Presentation policy for one inherited output descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputPolicy {
    /// Remove terminal controls before writing dynamic text to a terminal.
    Terminal,
    /// Preserve semantic UTF-8 bytes for a pipe or file.
    NonTerminal,
}

impl OutputPolicy {
    /// Select a presentation policy from one descriptor's terminal state.
    fn from_terminal(is_terminal: bool) -> Self {
        if is_terminal {
            Self::Terminal
        } else {
            Self::NonTerminal
        }
    }

    /// Return dynamic text in the representation appropriate for this sink.
    fn dynamic_text(self, text: &str) -> Cow<'_, str> {
        match self {
            Self::Terminal => Cow::Owned(sanitize_terminal_body(text)),
            Self::NonTerminal => Cow::Borrowed(text),
        }
    }

    /// Convert an owned dynamic body without cloning raw nonterminal text.
    fn dynamic_string(self, text: String) -> String {
        match self {
            Self::Terminal => sanitize_terminal_body(&text),
            Self::NonTerminal => text,
        }
    }
}

/// Apply the stderr presentation policy only to prompt-stdin error bodies.
fn sanitize_prompt_stdin_error(error: CliError, policy: OutputPolicy) -> CliError {
    let CliError::PromptStdin(error) = error else {
        return error;
    };
    let error = match error {
        PromptStdinError::Rejected { reason, message } => PromptStdinError::Rejected {
            reason,
            message: policy.dynamic_string(message),
        },
        PromptStdinError::PromptFailed { stage, message } => PromptStdinError::PromptFailed {
            stage,
            message: policy.dynamic_string(message),
        },
        PromptStdinError::ExecutionFailed { message } => PromptStdinError::ExecutionFailed {
            message: policy.dynamic_string(message),
        },
        error @ PromptStdinError::AdmissionTimeout { .. } => error,
    };
    CliError::PromptStdin(error)
}

fn parse_agent_prompt_index(prompt_id: &tau_proto::AgentPromptId) -> Option<u64> {
    prompt_id.as_str().rsplit_once('-')?.1.parse().ok()
}

fn write_text_block(
    output: &mut impl Write,
    policy: OutputPolicy,
    wrote_block: &mut bool,
    text: &str,
) -> io::Result<()> {
    if *wrote_block {
        output.write_all(b"\n\n")?;
    }
    output.write_all(policy.dynamic_text(text).as_bytes())?;
    *wrote_block = true;
    Ok(())
}

fn assistant_text_from_update(update: &ProviderResponseUpdated) -> Option<String> {
    let text = update
        .deltas
        .iter()
        .filter_map(|delta| match delta {
            ProviderResponseTextDelta::Message { text, .. } => Some(text.as_str()),
            ProviderResponseTextDelta::ReasoningText { .. }
            | ProviderResponseTextDelta::Suppressed => None,
        })
        .collect::<String>();
    (!text.is_empty()).then_some(text)
}

fn reasoning_text_from_update(update: &ProviderResponseUpdated) -> Option<String> {
    let text = update
        .deltas
        .iter()
        .filter_map(|delta| match delta {
            ProviderResponseTextDelta::ReasoningText { text, .. } => Some(text.as_str()),
            ProviderResponseTextDelta::Message { .. } | ProviderResponseTextDelta::Suppressed => {
                None
            }
        })
        .collect::<String>();
    (!text.is_empty()).then_some(text)
}

fn reasoning_text_from_output_items(output_items: &[ContextItem]) -> Option<String> {
    let text = output_items
        .iter()
        .filter_map(|item| match item {
            ContextItem::ReasoningText(reasoning) => Some(reasoning.text.as_str()),
            _ => None,
        })
        .collect::<String>();
    (!text.is_empty()).then_some(text)
}

fn assistant_text_from_output_items(output_items: &[ContextItem]) -> Option<String> {
    let text = output_items
        .iter()
        .filter(|item| {
            !matches!(item, ContextItem::Message(message)
            if message.phase == Some(tau_proto::MessagePhase::PartialAnswer))
        })
        .filter_map(assistant_text_from_context_item)
        .collect::<String>();
    (!text.is_empty()).then_some(text)
}

fn assistant_text_from_context_item(item: &ContextItem) -> Option<String> {
    match item {
        ContextItem::Message(message) if message.role == ContextRole::Assistant => Some(
            message
                .content
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text }
                    | ContentPart::SyntheticCompactionSummary { text }
                    | ContentPart::HarnessInternalText { text, .. } => text.as_str(),
                    ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => "",
                })
                .collect::<String>(),
        ),
        _ => None,
    }
}

fn terminated_reason(terminated: &AgentPromptTerminated) -> &'static str {
    match terminated.reason {
        tau_proto::AgentPromptTerminationReason::Stale => "stale",
        tau_proto::AgentPromptTerminationReason::Canceled => "canceled",
    }
}

#[cfg(test)]
mod tests;
