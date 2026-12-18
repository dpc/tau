//! `shell` tool and user-initiated `!`/`!!` command dispatch.

use std::{io as path_std_io, os as path_std_os, sync as path_std_sync, time as path_std_time};

use crate::tools as path_crate_tools;

mod decoded_capture;
mod output_stream;
#[cfg(all(test, unix))]
mod streaming_control_tests;
#[cfg(test)]
mod tests;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::task as path_std_task;

use decoded_capture::DecodedCapture;
pub(crate) use output_stream::OutputStreamCapture;
use tau_proto::{
    CborValue, Event, HarnessInputMessage, ShellProcessFacts, ShellTerminationReason,
    ToolUsePayload, ToolUseState, ToolUseStatus,
};
use tracing::{debug, trace};

use crate::Output;
use crate::argument::{argument_text, optional_argument_bool, optional_argument_text};
use crate::config::ShellConfig;
use crate::display::{ToolFailure, ToolOutput, ok_display, text_stats};
use crate::shell_output_spool::{MAX_SAVED_OUTPUT_BYTES, SavedArtifact};
use crate::shell_process::{ShellProcess, ShellStderr, ShellStdout};
use crate::tools::world::{RecordedShellUpdate, ShellWorld, WorldShellOutcome};
use crate::truncate::{
    MAX_OUTPUT_BYTES, MAX_OUTPUT_LINES, truncate_line_oriented_lines_with_byte_limit,
};

pub(crate) const SLOW_COMMAND_EXEC_TIME_THRESHOLD_SECS: u64 = 5;
const VCR_REPLAY_SPEEDUP: u64 = 100;
const MAX_CAPTURED_LINE_BYTES: usize = MAX_SAVED_OUTPUT_BYTES - 128;
mod user_capture;
use user_capture::UserCapture;
/// Native `output` body budget for model-shell results.
///
/// Small result metadata is deliberately outside this budget; this budget does
/// not cap fully rendered provider text.
pub(crate) const MAX_MODEL_SHELL_OUTPUT_BYTES: usize = 15 * 1024;
const USER_OUTPUT_TRUNCATED_MARKER: &str = "[output truncated]";
/// Filesystem access mode ext-shell infers for a shell command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ShellAccessMode {
    /// Command is treated as read-only filesystem access.
    ReadOnly,
    /// Command is treated as read-write filesystem access.
    ReadWrite,
}

impl ShellAccessMode {
    fn display_label(self) -> &'static str {
        match self {
            Self::ReadOnly => "ro",
            Self::ReadWrite => "rw",
        }
    }
}

/// Shell mode plus whether the UI should render the mode chip.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ShellCommandMode {
    /// Read-write execution with no UI mode chip. Used when `dir_lock` is
    /// disabled and shell commands behave like ordinary host commands.
    HiddenReadWrite,
    /// Inferred execution mode shown in UI state. Used when `dir_lock` is
    /// enabled, so the mode communicates lock-derived shell semantics.
    Visible(ShellAccessMode),
}

impl ShellCommandMode {
    /// Read-write shell execution with no UI mode chip.
    pub(crate) const READ_WRITE_HIDDEN: Self = Self::HiddenReadWrite;

    /// Build a visible inferred mode for directory-lock-enabled shells.
    pub(crate) fn visible(access: ShellAccessMode) -> Self {
        Self::Visible(access)
    }

    fn access(self) -> ShellAccessMode {
        match self {
            Self::HiddenReadWrite => ShellAccessMode::ReadWrite,
            Self::Visible(access) => access,
        }
    }

    pub(crate) fn display_label(self) -> Option<&'static str> {
        match self {
            Self::HiddenReadWrite => None,
            Self::Visible(access) => Some(access.display_label()),
        }
    }
}

/// Build the provider-owned display descriptor published as the first progress
/// event after `tool.started`.
pub(crate) fn initial_display(
    surface: crate::tools::ShellSurface,
    arguments: &CborValue,
    command_mode: ShellCommandMode,
) -> ToolUseState {
    let command = argument_text(arguments, surface.command_argument()).unwrap_or_default();
    let (args, payload) = command_display(&command);
    ToolUseState {
        args,
        mode: command_mode.display_label().unwrap_or_default().to_owned(),
        status: ToolUseStatus::InProgress,
        status_text: tau_proto::PROGRESS_INDICATOR_TEXT.to_owned(),
        payload,
        ..Default::default()
    }
}

/// Build a lock-wait display without copying an unbounded command.
pub(crate) fn bounded_lock_wait_display(
    surface: crate::tools::ShellSurface,
    arguments: &CborValue,
    command_mode: ShellCommandMode,
    max_bytes: usize,
) -> ToolUseState {
    let command = borrowed_text_field(arguments, surface.command_argument()).unwrap_or_default();
    let first_line = command.lines().next().unwrap_or_default();
    const EDGE_CHARS: usize = 20;
    let head = first_line.chars().take(EDGE_CHARS).collect::<String>();
    let tail = first_line
        .chars()
        .rev()
        .take(EDGE_CHARS)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    let shortened = first_line.chars().take(EDGE_CHARS * 2 + 1).count() > EDGE_CHARS * 2;
    let args = if shortened {
        format!("{head}…{tail}")
    } else {
        first_line.to_owned()
    };
    let payload = (command.contains('\n') || shortened).then(|| ToolUsePayload::Text {
        text: bounded_utf8_prefix(command, max_bytes),
    });
    ToolUseState {
        args,
        mode: command_mode.display_label().unwrap_or_default().to_owned(),
        status: ToolUseStatus::InProgress,
        status_text: tau_proto::PROGRESS_INDICATOR_TEXT.to_owned(),
        payload,
        ..Default::default()
    }
}

pub(super) fn borrowed_text_field<'a>(arguments: &'a CborValue, field: &str) -> Option<&'a str> {
    let CborValue::Map(entries) = arguments else {
        return None;
    };
    entries.iter().find_map(|(key, value)| match (key, value) {
        (CborValue::Text(key), CborValue::Text(value)) if key == field => Some(value.as_str()),
        _ => None,
    })
}

fn bounded_utf8_prefix(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes.saturating_sub(3).min(text.len());
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!("{}...", &text[..end])
}

/// Outcome of executing a model shell call without a local execution deadline.
/// Natural process exits, including failures and signals, produce structured
/// results. An effective cancellation request produces a separate cancelled
/// outcome; invocation, configuration, and spawn failures remain tool errors.
#[derive(Debug)]
pub(crate) enum CommandOutcome {
    Finished(Box<ToolOutput>),
    Cancelled {
        /// Available final text, excluding earlier accepted stream batches.
        output: Option<String>,
    },
}

/// Generic-shell test adapter for the production cancellable execution path.
#[cfg(test)]
pub(crate) fn run_command_cancellable(
    call_id: &str,
    arguments: &CborValue,
    shell_config: &ShellConfig,
    command_mode: ShellCommandMode,
    enforce_ro_bind: bool,
    cancel_rx: Option<mpsc::Receiver<()>>,
    world: &mut ShellWorld,
) -> Result<CommandOutcome, ToolFailure> {
    run_command_cancellable_for_tool(
        ShellInvocation {
            surface: path_crate_tools::ShellSurface::Generic,
            call_id,
            arguments,
            authorized_cwd: None,
            output_stream: None,
        },
        shell_config,
        command_mode,
        enforce_ro_bind,
        cancel_rx,
        world,
    )
}

/// Identity and arguments for one shell tool invocation.
pub(crate) struct ShellInvocation<'a> {
    /// Optional incremental publisher; absent in final-only recording adapters.
    pub(crate) output_stream: Option<OutputStreamCapture>,
    /// Provider-facing shell surface selecting its argument dialect.
    pub(crate) surface: crate::tools::ShellSurface,
    /// Stable tool call id used by recording and replay.
    pub(crate) call_id: &'a str,
    /// Decoded function arguments for this invocation.
    pub(crate) arguments: &'a CborValue,
    /// Canonical operational cwd retained from pre-VCR authorization.
    pub(crate) authorized_cwd: Option<&'a Path>,
}

/// Execute one shell tool call using that surface's directory argument.
pub(crate) fn run_command_cancellable_for_tool(
    invocation: ShellInvocation<'_>,
    shell_config: &ShellConfig,
    command_mode: ShellCommandMode,
    enforce_ro_bind: bool,
    cancel_rx: Option<mpsc::Receiver<()>>,
    world: &mut ShellWorld,
) -> Result<CommandOutcome, ToolFailure> {
    let mut outcome = run_or_replay_shell(
        invocation,
        shell_config,
        command_mode,
        enforce_ro_bind,
        cancel_rx,
        world,
    )?;
    // Decorate only after recording or restoring the exec capture: display
    // facts may include an ephemeral path.
    if world.split_capture
        && let CommandOutcome::Finished(output) = &mut outcome
    {
        crate::display::describe_output_limits(&mut output.display, &output.result);
    }
    Ok(outcome)
}

fn run_or_replay_shell(
    invocation: ShellInvocation<'_>,
    shell_config: &ShellConfig,
    command_mode: ShellCommandMode,
    enforce_ro_bind: bool,
    cancel_rx: Option<mpsc::Receiver<()>>,
    world: &mut ShellWorld,
) -> Result<CommandOutcome, ToolFailure> {
    let ShellInvocation {
        surface,
        call_id,
        arguments,
        authorized_cwd,
        mut output_stream,
    } = invocation;
    validate_surface_arguments(surface, arguments)?;
    if !optional_argument_bool(arguments, "stream")
        .map_err(ToolFailure::from)?
        .unwrap_or(true)
        && let Some(stream) = output_stream.as_mut()
    {
        stream.disable_updates();
    }
    let updates = world.replay_shell_updates();
    if let Some(outcome) = world.replay_shell_outcome()? {
        return replay_shell_outcome(call_id, outcome, cancel_rx, output_stream, updates);
    }

    let started = path_std_time::Instant::now();
    let recording = if world.is_recording()
        && let Some(stream) = output_stream.as_mut()
    {
        let recording = path_std_sync::Arc::default();
        stream.record_to(started, path_std_sync::Arc::clone(&recording));
        Some(recording)
    } else {
        None
    };
    let outcome = run_command_live_for_surface_with_authorized_cwd(
        surface,
        arguments,
        shell_config,
        command_mode,
        enforce_ro_bind,
        authorized_cwd,
        ShellRunControl {
            split_capture: world.split_capture,
            cancel_rx,
            output_stream,
        },
    )?;
    let elapsed_ms = elapsed_millis(started.elapsed());
    if let Some(recording) = recording {
        world.record_shell_updates(std::mem::take(
            &mut *recording.lock().unwrap_or_else(|error| error.into_inner()),
        ));
    }
    if world.is_recording() {
        let recorded = match &outcome {
            CommandOutcome::Finished(output) => WorldShellOutcome::Finished {
                result: output.result.clone(),
                display: Box::new(output.display.clone()),
                elapsed_ms,
                saved_output: None,
            },
            CommandOutcome::Cancelled { output } => WorldShellOutcome::Cancelled {
                output: output.clone(),
            },
        };
        world.record_shell_outcome(recorded);
    }
    Ok(outcome)
}

/// Generic-shell test adapter for direct live process execution.
#[cfg(test)]
pub(crate) fn run_command_live(
    arguments: &CborValue,
    shell_config: &ShellConfig,
    command_mode: ShellCommandMode,
    enforce_ro_bind: bool,
    cancel_rx: Option<mpsc::Receiver<()>>,
) -> Result<CommandOutcome, ToolFailure> {
    run_command_live_for_surface(
        path_crate_tools::ShellSurface::Generic,
        arguments,
        shell_config,
        command_mode,
        enforce_ro_bind,
        cancel_rx,
    )
}

/// Run one live shell tool call using that surface's directory argument.
#[cfg(test)]
pub(crate) fn run_command_live_for_surface(
    surface: crate::tools::ShellSurface,
    arguments: &CborValue,
    shell_config: &ShellConfig,
    command_mode: ShellCommandMode,
    enforce_ro_bind: bool,
    cancel_rx: Option<mpsc::Receiver<()>>,
) -> Result<CommandOutcome, ToolFailure> {
    let authorized_cwd = prepare_tool_invocation(surface, arguments, shell_config)?;
    run_command_live_for_surface_with_authorized_cwd(
        surface,
        arguments,
        shell_config,
        command_mode,
        enforce_ro_bind,
        authorized_cwd.as_deref(),
        ShellRunControl {
            split_capture: false,
            cancel_rx,
            output_stream: None,
        },
    )
}

/// Per-invocation lifecycle inputs owned by the process coordinator.
struct ShellRunControl {
    /// Collect a separate machine prefix for an exec child.
    split_capture: bool,
    /// Optional explicit cancellation receiver.
    cancel_rx: Option<mpsc::Receiver<()>>,
    /// Optional bounded output publisher reserved before command effects.
    output_stream: Option<OutputStreamCapture>,
}

/// Run one live shell tool call after any pre-replay authorization.
fn run_command_live_for_surface_with_authorized_cwd(
    surface: crate::tools::ShellSurface,
    arguments: &CborValue,
    shell_config: &ShellConfig,
    command_mode: ShellCommandMode,
    enforce_ro_bind: bool,
    authorized_cwd: Option<&std::path::Path>,
    control: ShellRunControl,
) -> Result<CommandOutcome, ToolFailure> {
    let command =
        argument_text(arguments, surface.command_argument()).map_err(ToolFailure::from)?;
    validate_surface_arguments(surface, arguments)?;
    let cwd = optional_argument_text(arguments, surface.directory_argument())
        .map_err(ToolFailure::from)?;
    let cwd = authorized_cwd
        .map(Path::to_path_buf)
        .or_else(|| cwd.map(PathBuf::from));
    let display_mode = command_mode.display_label().unwrap_or_default();
    let (display_args, display_payload) = command_display(&command);
    debug!(
        command = %command,
        cwd = ?cwd,
        "starting shell command"
    );
    let child = shell_config
        .spawn_isolated(
            &command,
            cwd.as_deref(),
            command_mode.access() == ShellAccessMode::ReadOnly,
            enforce_ro_bind,
        )
        .map_err(|error| {
            ToolFailure::from(format!("failed to start shell command: {error}"))
                .with_args(display_args.clone())
                .with_mode(display_mode)
                .with_payload(display_payload.clone())
                .with_details(command_details_value(CommandDetails {
                    status: None,
                    signal: None,
                    duration_seconds: None,
                    termination_reason: ShellTerminationReason::StartError,
                    total_lines: None,
                    total_bytes: None,
                    output: String::new(),
                    truncated: false,
                    valid_utf8: true,
                    saved_output: None,
                }))
        })?;

    let child_id = child.child.id();
    debug!(child_id, "shell command spawned");
    let started = path_std_time::Instant::now();
    let mut wait = wait_for_command_stream(
        child,
        control.cancel_rx,
        CapturedOutput {
            stream: control.output_stream,
            decoded: control.split_capture.then(DecodedCapture::default),
            ..Default::default()
        },
    );
    let elapsed = started.elapsed();
    let duration_seconds =
        if path_std_time::Duration::from_secs(SLOW_COMMAND_EXEC_TIME_THRESHOLD_SECS) < elapsed {
            Some(elapsed.as_secs_f64().ceil() as u64)
        } else {
            None
        };

    let status_code = wait.status_code;
    let signal = wait.signal;
    let streamed = wait
        .output
        .stream
        .as_ref()
        .is_some_and(OutputStreamCapture::emitted);
    let tail = wait.output.stream.as_mut().map(OutputStreamCapture::finish);

    if wait.cancelled {
        debug!(child_id, duration_seconds = ?duration_seconds, "shell command cancelled");
        return Ok(CommandOutcome::Cancelled { output: tail });
    }

    let output_trunc = wait.output.truncate();
    let use_stream_tail = streamed || (tail.is_some() && output_trunc.was_truncated);
    let display_stats = text_stats(&output_trunc.content);

    let decoded = wait.output.decoded.take();
    let save_requested = match &decoded {
        Some(capture) => capture.truncated,
        None => output_trunc.was_truncated || streamed,
    };
    let saved_output = save_requested.then(|| {
        match crate::shell_output_spool::save(
            &wait.output.saved_output,
            wait.output.saved_output_incomplete,
        ) {
            Ok(saved) => SavedArtifact::Available(saved),
            Err(_) => SavedArtifact::Unavailable,
        }
    });
    let mut result = command_details_output(CommandDetails {
        status: status_code,
        signal,
        duration_seconds,
        termination_reason: wait.termination_reason,
        total_lines: output_trunc
            .was_truncated
            .then_some(output_trunc.total_lines),
        total_bytes: output_trunc
            .was_truncated
            .then_some(output_trunc.total_bytes),
        output: output_trunc.content,
        truncated: output_trunc.was_truncated,
        valid_utf8: !wait.had_invalid_utf8,
        saved_output,
    });
    if use_stream_tail {
        result = result.stream_tail(tail.unwrap_or_default());
    } else if decoded.is_some() {
        let tail = result.body_text().to_owned();
        result = result.stream_tail(tail);
    }
    if let Some(capture) = decoded {
        result = result.shell_capture(tau_proto::ShellCapture {
            stdout: capture.stdout,
            stderr: capture.stderr,
            truncated: capture.truncated,
            valid_utf8: !wait.had_invalid_utf8,
        });
    }
    let mut result = result.into_cbor().expect("valid command output");
    // The harness has a separate, smaller final-rendering allowance. Preserve
    // ordinary shell-file inspection when that rendering (including headers and
    // sanitization) omits bytes even though the native body fitted its budget.
    if !control.split_capture
        && !save_requested
        && tau_proto::ToolFinalOutput::capture(
            &result,
            tau_proto::ProviderToolResultStatus::Success,
        )
        .omitted_bytes
            != 0
    {
        let output =
            tau_proto::ToolOutput::from_cbor(&result).expect("command details are explicit output");
        let retention = crate::shell_output_spool::retention(
            &wait.output.saved_output,
            wait.output.saved_output_incomplete,
            None,
        );
        result = output
            .output_retention(retention)
            .into_cbor()
            .expect("valid spool facts");
    }

    let mut display = if wait.termination_reason == ShellTerminationReason::Exit {
        let mut display = ok_display(display_args);
        if let Some(code) = status_code.filter(|code| *code != 0) {
            display.info_chips.push(format!("exit: {code}"));
        }
        display
    } else {
        let exit_label = status_code
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let status_text = if wait.timed_out {
            "timeout".to_owned()
        } else if let Some(signal) = signal {
            format!("signal {signal}")
        } else {
            exit_label
        };
        ToolUseState {
            args: display_args,
            status: ToolUseStatus::Error,
            status_text,
            ..Default::default()
        }
    };
    display.mode = display_mode.to_owned();
    display.payload = display_payload;
    display.stats = display_stats;
    if !control.split_capture {
        crate::display::describe_output_limits(&mut display, &result);
    }
    debug!(
        child_id,
        status_code = ?wait.status_code,
        signal = ?wait.signal,
        timed_out = wait.timed_out,
        duration_seconds = ?duration_seconds,
        "shell command finished"
    );
    Ok(CommandOutcome::Finished(Box::new(ToolOutput {
        result,
        provider_content: Vec::new(),
        display,
    })))
}

/// Validate and authorize a shell invocation before any VCR access or spawn.
pub(crate) fn prepare_tool_invocation(
    surface: crate::tools::ShellSurface,
    arguments: &CborValue,
    shell_config: &ShellConfig,
) -> Result<Option<PathBuf>, ToolFailure> {
    let command =
        argument_text(arguments, surface.command_argument()).map_err(ToolFailure::from)?;
    validate_surface_arguments(surface, arguments)?;
    let cwd = optional_argument_text(arguments, surface.directory_argument())
        .map_err(ToolFailure::from)?
        .map(PathBuf::from)
        .map_or_else(std::env::current_dir, Ok)
        .map_err(|error| {
            ToolFailure::from(format!("failed to resolve shell command workdir: {error}"))
        })?;
    shell_config
        .authorize(&command, &cwd)
        .map_err(ToolFailure::from)
}

fn validate_surface_arguments(
    surface: crate::tools::ShellSurface,
    arguments: &CborValue,
) -> Result<(), ToolFailure> {
    if surface == path_crate_tools::ShellSurface::ChatGpt
        && optional_argument_text(arguments, "cwd")
            .map_err(ToolFailure::from)?
            .is_some()
    {
        return Err(ToolFailure::new(
            "argument `cwd` is not supported by `exec_command`; use call-local `workdir`"
                .to_owned(),
        ));
    }
    optional_argument_text(arguments, surface.directory_argument()).map_err(ToolFailure::from)?;
    optional_argument_bool(arguments, "stream").map_err(ToolFailure::from)?;
    Ok(())
}

fn replay_shell_outcome(
    key: &str,
    outcome: WorldShellOutcome,
    cancel_rx: Option<mpsc::Receiver<()>>,
    mut output_stream: Option<OutputStreamCapture>,
    updates: Vec<RecordedShellUpdate>,
) -> Result<CommandOutcome, ToolFailure> {
    let mut previous_ms = 0;
    let mut bytes = 0usize;
    if updates.len() > tau_proto::MAX_TOOL_OUTPUT_UPDATES as usize {
        return Err(ToolFailure::new(
            "vcr shell output exceeds the batch count limit",
        ));
    }
    // Validate the entire series before exposing any replayed output.
    for update in &updates {
        bytes = bytes.saturating_add(update.text.len());
        if update.text.len() > tau_proto::MAX_TOOL_OUTPUT_CHUNK_BYTES
            || bytes > tau_proto::MAX_TOOL_OUTPUT_LIVE_BYTES
            || (update.text.is_empty() && update.omitted_bytes == 0)
            || update.elapsed_ms < previous_ms
        {
            return Err(ToolFailure::new(
                "vcr shell output has invalid bounded batch data",
            ));
        }
        previous_ms = update.elapsed_ms;
    }
    if let WorldShellOutcome::Finished { elapsed_ms, .. } = &outcome
        && previous_ms > *elapsed_ms
    {
        return Err(ToolFailure::new(
            "vcr shell output occurs after its terminal",
        ));
    }
    previous_ms = 0;
    for update in updates {
        let Some(stream) = output_stream.as_mut() else {
            return Err(ToolFailure::new(
                "vcr shell output requires a streaming invocation",
            ));
        };
        let delay = path_std_time::Duration::from_millis(
            (update.elapsed_ms - previous_ms).div_ceil(VCR_REPLAY_SPEEDUP),
        );
        if let Some(cancel_rx) = cancel_rx.as_ref() {
            let deadline = path_std_time::Instant::now() + delay;
            match cancel_rx.recv_timeout(delay) {
                Ok(()) => {
                    return Err(ToolFailure::new(format!(
                        "vcr replay for {key} cancelled before recorded output"
                    )));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(
                        deadline.saturating_duration_since(path_std_time::Instant::now()),
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        } else {
            std::thread::sleep(delay);
        }
        previous_ms = update.elapsed_ms;
        stream.replay(update);
    }
    match outcome {
        WorldShellOutcome::Finished {
            result,
            display,
            elapsed_ms,
            saved_output: _,
        } => {
            if cancel_rx.as_ref().is_some_and(|rx| rx.try_recv().is_ok()) {
                return Err(ToolFailure::new(format!(
                    "vcr replay for {key} expected finished shell call but cancellation was requested"
                )));
            }
            sleep_for_replay_elapsed(elapsed_ms.saturating_sub(previous_ms));
            if cancel_rx.as_ref().is_some_and(|rx| rx.try_recv().is_ok()) {
                return Err(ToolFailure::new(format!(
                    "vcr replay for {key} expected finished shell call but cancellation was requested"
                )));
            }
            Ok(CommandOutcome::Finished(Box::new(ToolOutput {
                result,
                provider_content: Vec::new(),
                display: *display,
            })))
        }
        WorldShellOutcome::Cancelled { output } => {
            let Some(cancel_rx) = cancel_rx else {
                return Err(ToolFailure::new(format!(
                    "vcr replay for {key} expected shell cancellation but call is not cancellable"
                )));
            };
            match cancel_rx.recv() {
                Ok(()) => Ok(CommandOutcome::Cancelled { output }),
                Err(mpsc::RecvError) => Err(ToolFailure::new(format!(
                    "vcr replay for {key} expected shell cancellation but cancellation channel closed"
                ))),
            }
        }
    }
}

fn elapsed_millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

fn sleep_for_replay_elapsed(elapsed_ms: u64) {
    if elapsed_ms == 0 {
        return;
    }
    std::thread::sleep(path_std_time::Duration::from_millis(
        elapsed_ms.div_ceil(VCR_REPLAY_SPEEDUP),
    ));
}

/// Run a user-initiated `!`/`!!` shell command, streaming stdout and
/// stderr back as `ShellCommandProgress` chunks while they arrive and
/// emitting `ShellCommandFinished` with bounded native output and saved-output
/// recovery metadata when the child exits.
pub(crate) fn dispatch_user_shell_command(
    cmd: tau_proto::UiShellCommand,
    shell_config: ShellConfig,
    tx: &Output,
    cancel_rx: mpsc::Receiver<()>,
    cwd: PathBuf,
) {
    crate::shell_output_spool::note_call();
    if cancel_rx.try_recv().is_ok() {
        send_user_shell_finished(cmd, "cancelled before execution".to_owned(), None, true, tx);
        return;
    }
    let cwd = match shell_config.authorize(&cmd.command, &cwd) {
        Ok(Some(canonical)) => canonical,
        Ok(None) => cwd,
        Err(error) => {
            send_user_shell_finished(cmd, error, None, false, tx);
            return;
        }
    };
    let child = match shell_config.spawn_isolated(&cmd.command, Some(&cwd), false, false) {
        Ok(child) => child,
        Err(err) => {
            send_user_shell_finished(
                cmd,
                format!("failed to start shell command: {err}"),
                None,
                false,
                tx,
            );
            return;
        }
    };

    #[cfg(unix)]
    dispatch_user_shell_command_unix(cmd, child, shell_config.user_command_timeout, tx, cancel_rx);
    #[cfg(not(unix))]
    dispatch_user_shell_command_blocking(
        cmd,
        child,
        shell_config.user_command_timeout,
        tx,
        cancel_rx,
    );
}

fn send_user_shell_finished(
    cmd: tau_proto::UiShellCommand,
    output: String,
    exit_code: Option<i32>,
    cancelled: bool,
    tx: &Output,
) {
    publish_user_shell_finished(cmd, output, None, exit_code, cancelled, tx);
}

fn publish_user_shell_finished(
    cmd: tau_proto::UiShellCommand,
    output: String,
    agent_output: Option<tau_proto::ToolOutput>,
    exit_code: Option<i32>,
    cancelled: bool,
    tx: &Output,
) {
    let finished = tau_proto::ShellCommandFinished {
        command_id: cmd.command_id,
        session_id: cmd.session_id,
        command: cmd.command,
        include_in_context: cmd.include_in_context,
        target_agent_id: cmd.target_agent_id,
        output,
        exit_code,
        cancelled,
    };
    let _ = tx.finish_user_shell(finished, agent_output);
}

/// Shared live-progress budget across user-shell stdout and stderr.
#[derive(Default)]
struct UserProgressBudget {
    /// Bytes forwarded across both streams.
    bytes: usize,
    /// Whether the shared budget has emitted its truncation marker.
    clipped: bool,
}

impl UserProgressBudget {
    fn chunk(&mut self, chunk: &str) -> Option<String> {
        if self.clipped {
            return None;
        }
        let content_limit = MAX_OUTPUT_BYTES.saturating_sub(USER_OUTPUT_TRUNCATED_MARKER.len());
        if self.bytes < content_limit {
            let remaining = content_limit - self.bytes;
            let mut end = remaining.min(chunk.len());
            while !chunk.is_char_boundary(end) {
                end -= 1;
            }
            self.bytes += end;
            if end == chunk.len() {
                return Some(chunk.to_owned());
            }
            self.bytes = MAX_OUTPUT_BYTES;
            self.clipped = true;
            return Some(format!("{}{USER_OUTPUT_TRUNCATED_MARKER}", &chunk[..end]));
        }
        self.clipped = true;
        self.bytes = MAX_OUTPUT_BYTES;
        Some(USER_OUTPUT_TRUNCATED_MARKER.to_owned())
    }
}

#[cfg(unix)]
const USER_SHELL_READ_CHUNK_BYTES: usize = 8192;
#[cfg(unix)]
const SHELL_READ_ATTEMPTS_PER_PASS: usize = 32;
#[cfg(unix)]
const USER_SHELL_DRAIN_AFTER_DONE: std::time::Duration = path_std_time::Duration::from_millis(50);

#[cfg(unix)]
fn set_user_shell_nonblocking(fd: path_std_os::fd::RawFd) {
    #[allow(unsafe_code)]
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if 0 <= flags {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(unix)]
fn read_available_user_shell<R: std::io::Read>(
    pipe: &mut Option<R>,
    stream: tau_proto::ShellStream,
    command_id: &tau_proto::ShellCommandId,
    target_agent_id: &Option<tau_proto::AgentId>,
    capture: &mut UserCapture,
    tx: &Output,
) {
    let Some(pipe_ref) = pipe.as_mut() else {
        return;
    };

    let mut close_pipe = false;
    let mut buf = [0u8; USER_SHELL_READ_CHUNK_BYTES];
    for _ in 0..SHELL_READ_ATTEMPTS_PER_PASS {
        match pipe_ref.read(&mut buf) {
            Ok(0) => {
                close_pipe = true;
                break;
            }
            Ok(n) => {
                if let Some(chunk) = capture.observe_bytes(stream, &buf[..n]) {
                    let _ = tx.send(HarnessInputMessage::emit(
                        Event::ShellCommandProgressReported(tau_proto::ShellCommandProgress {
                            command_id: command_id.clone(),
                            stream,
                            chunk,
                            target_agent_id: target_agent_id.clone(),
                        }),
                    ));
                }
            }
            Err(error) if error.kind() == path_std_io::ErrorKind::WouldBlock => break,
            Err(_) => {
                close_pipe = true;
                break;
            }
        }
    }
    if close_pipe {
        *pipe = None;
    }
}

#[cfg(unix)]
enum UserShellEvent {
    Exited(std::process::ExitStatus),
    WaitFailed,
    Cancelled,
}

#[cfg(unix)]
fn apply_user_shell_event(
    event: UserShellEvent,
    status: &mut Option<std::process::ExitStatus>,
    wait_failed: &mut bool,
    cancelled: &mut bool,
) -> bool {
    match event {
        UserShellEvent::Exited(received) => {
            *status = Some(received);
            true
        }
        UserShellEvent::WaitFailed => {
            *wait_failed = true;
            true
        }
        UserShellEvent::Cancelled => {
            *cancelled = true;
            false
        }
    }
}

#[cfg(unix)]
fn collect_user_shell_status(
    event_rx: &mpsc::Receiver<UserShellEvent>,
    status: &mut Option<std::process::ExitStatus>,
    wait_failed: &mut bool,
    cancelled: &mut bool,
) -> bool {
    use std::sync::mpsc::TryRecvError;

    if status.is_some() || *wait_failed {
        return true;
    }
    match event_rx.try_recv() {
        Ok(event) => apply_user_shell_event(event, status, wait_failed, cancelled),
        Err(TryRecvError::Disconnected) => {
            *wait_failed = true;
            true
        }
        Err(TryRecvError::Empty) => false,
    }
}

#[cfg(unix)]
fn wait_for_user_shell_event_until(
    event_rx: &mpsc::Receiver<UserShellEvent>,
    deadline: std::time::Instant,
    status: &mut Option<std::process::ExitStatus>,
    wait_failed: &mut bool,
    cancelled: &mut bool,
) {
    let timeout = deadline.saturating_duration_since(path_std_time::Instant::now());
    match event_rx.recv_timeout(timeout) {
        Ok(event) => {
            let _ = apply_user_shell_event(event, status, wait_failed, cancelled);
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            *wait_failed = true;
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {}
    }
}

#[cfg(unix)]
fn user_shell_poll_timeout_ms(deadline: std::time::Instant) -> i32 {
    let now = path_std_time::Instant::now();
    if deadline <= now {
        return 0;
    }
    let remaining = deadline - now;
    i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX)
}

#[cfg(unix)]
fn drain_user_shell_wake_fd(wake_read: &path_std_os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;

    let mut buf = [0u8; 16];
    loop {
        #[allow(unsafe_code)]
        let n = unsafe {
            libc::read(
                wake_read.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if 0 < n {
            continue;
        }
        break;
    }
}

#[cfg(unix)]
fn push_user_shell_poll_fd(poll_fds: &mut Vec<libc::pollfd>, fd: path_std_os::fd::RawFd) {
    poll_fds.push(libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    });
}

#[cfg(unix)]
fn user_shell_poll_fds(
    stdout_pipe: Option<&ShellStdout>,
    stderr_pipe: Option<&ShellStderr>,
    wake_read: Option<&path_std_os::fd::OwnedFd>,
) -> Vec<libc::pollfd> {
    use std::os::fd::AsRawFd;

    let mut poll_fds = Vec::new();
    if let Some(pipe) = stdout_pipe {
        push_user_shell_poll_fd(&mut poll_fds, pipe.as_raw_fd());
    }
    if let Some(pipe) = stderr_pipe {
        push_user_shell_poll_fd(&mut poll_fds, pipe.as_raw_fd());
    }
    if let Some(wake_read) = wake_read {
        push_user_shell_poll_fd(&mut poll_fds, wake_read.as_raw_fd());
    }
    poll_fds
}

#[cfg(unix)]
fn dispatch_user_shell_command_unix(
    cmd: tau_proto::UiShellCommand,
    mut process: ShellProcess,
    timeout: path_std_time::Duration,
    tx: &Output,
    cancel_rx: mpsc::Receiver<()>,
) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let pid = process.child.id();
    debug!(
        pid,
        timeout_ms = timeout.as_millis(),
        "waiting for user shell child"
    );

    let mut stdout_pipe = process.stdout.take();
    let mut stderr_pipe = process.stderr.take();
    #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
    let mut output_users = process.output_users.take();
    if let Some(pipe) = stdout_pipe.as_ref() {
        set_user_shell_nonblocking(pipe.as_raw_fd());
    }
    if let Some(pipe) = stderr_pipe.as_ref() {
        set_user_shell_nonblocking(pipe.as_raw_fd());
    }

    let mut wake_fds = [0; 2];
    #[allow(unsafe_code)]
    let wake_pipe_ok = unsafe { libc::pipe(wake_fds.as_mut_ptr()) == 0 };
    let (wake_read, wake_write) = if wake_pipe_ok {
        #[allow(unsafe_code)]
        unsafe {
            (
                Some(OwnedFd::from_raw_fd(wake_fds[0])),
                Some(OwnedFd::from_raw_fd(wake_fds[1])),
            )
        }
    } else {
        (None, None)
    };
    if let Some(wake_read) = wake_read.as_ref() {
        set_user_shell_nonblocking(wake_read.as_raw_fd());
    }
    let waiter_wake_read = wake_read.as_ref().and_then(|wake_read| {
        #[allow(unsafe_code)]
        let fd = unsafe { libc::dup(wake_read.as_raw_fd()) };
        if 0 <= fd {
            #[allow(unsafe_code)]
            unsafe {
                Some(OwnedFd::from_raw_fd(fd))
            }
        } else {
            None
        }
    });
    let cancel_wake_write = wake_write.as_ref().and_then(|wake_write| {
        #[allow(unsafe_code)]
        let fd = unsafe { libc::dup(wake_write.as_raw_fd()) };
        if 0 <= fd {
            #[allow(unsafe_code)]
            unsafe {
                Some(OwnedFd::from_raw_fd(fd))
            }
        } else {
            None
        }
    });
    let (event_tx, event_rx) = mpsc::channel::<UserShellEvent>();
    let cancel_event_tx = event_tx.clone();
    let cancelled_by_request = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::clone(&cancelled_by_request);
    let _cancel_waiter = std::thread::spawn(move || {
        if cancel_rx.recv().is_ok() {
            cancel_flag.store(true, Ordering::SeqCst);
            let _ = cancel_event_tx.send(UserShellEvent::Cancelled);
            if let Some(wake_write) = cancel_wake_write {
                let byte = [1u8];
                #[allow(unsafe_code)]
                unsafe {
                    let _ = libc::write(
                        wake_write.as_raw_fd(),
                        byte.as_ptr().cast::<libc::c_void>(),
                        byte.len(),
                    );
                }
            }
        }
    });

    let _waiter = std::thread::spawn(move || {
        let _wake_read_guard = waiter_wake_read;
        let status = process.child.wait();
        debug!(pid, status = ?status, "user shell child waiter finished");
        match status {
            Ok(status) => {
                let _ = event_tx.send(UserShellEvent::Exited(status));
            }
            Err(_) => {
                let _ = event_tx.send(UserShellEvent::WaitFailed);
            }
        }
        if let Some(wake_write) = wake_write {
            let byte = [1u8];
            #[allow(unsafe_code)]
            unsafe {
                let _ = libc::write(
                    wake_write.as_raw_fd(),
                    byte.as_ptr().cast::<libc::c_void>(),
                    byte.len(),
                );
            }
        }
    });

    let mut capture = UserCapture::new(cmd.include_in_context);
    let mut status = None;
    let mut wait_failed = false;
    let mut timed_out = false;
    let mut cancelled = false;
    let deadline = path_std_time::Instant::now() + timeout;

    loop {
        read_available_user_shell(
            &mut stdout_pipe,
            tau_proto::ShellStream::Stdout,
            &cmd.command_id,
            &cmd.target_agent_id,
            &mut capture,
            tx,
        );
        read_available_user_shell(
            &mut stderr_pipe,
            tau_proto::ShellStream::Stderr,
            &cmd.command_id,
            &cmd.target_agent_id,
            &mut capture,
            tx,
        );
        if collect_user_shell_status(&event_rx, &mut status, &mut wait_failed, &mut cancelled) {
            break;
        }
        if cancelled_by_request.load(Ordering::SeqCst) {
            cancelled = true;
            kill_process_group_by_pid(pid);
            break;
        }
        let now = path_std_time::Instant::now();
        if deadline <= now {
            timed_out = true;
            kill_process_group_by_pid(pid);
            break;
        }

        let mut poll_fds = user_shell_poll_fds(
            stdout_pipe.as_ref(),
            stderr_pipe.as_ref(),
            wake_read.as_ref(),
        );

        if poll_fds.is_empty() {
            wait_for_user_shell_event_until(
                &event_rx,
                deadline,
                &mut status,
                &mut wait_failed,
                &mut cancelled,
            );
            continue;
        }

        #[allow(unsafe_code)]
        unsafe {
            let _ = libc::poll(
                poll_fds.as_mut_ptr(),
                poll_fds.len() as libc::nfds_t,
                user_shell_poll_timeout_ms(deadline),
            );
        }
        if let Some(wake_read) = wake_read.as_ref() {
            drain_user_shell_wake_fd(wake_read);
        }
        if cancelled_by_request.load(Ordering::SeqCst) {
            cancelled = true;
            kill_process_group_by_pid(pid);
            break;
        }
    }

    #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
    drop(output_users.take());
    let drain_deadline = path_std_time::Instant::now() + USER_SHELL_DRAIN_AFTER_DONE;
    loop {
        read_available_user_shell(
            &mut stdout_pipe,
            tau_proto::ShellStream::Stdout,
            &cmd.command_id,
            &cmd.target_agent_id,
            &mut capture,
            tx,
        );
        read_available_user_shell(
            &mut stderr_pipe,
            tau_proto::ShellStream::Stderr,
            &cmd.command_id,
            &cmd.target_agent_id,
            &mut capture,
            tx,
        );
        let _ = collect_user_shell_status(&event_rx, &mut status, &mut wait_failed, &mut cancelled);
        if (stdout_pipe.is_none() && stderr_pipe.is_none())
            || drain_deadline <= path_std_time::Instant::now()
        {
            break;
        }

        let mut poll_fds = user_shell_poll_fds(stdout_pipe.as_ref(), stderr_pipe.as_ref(), None);
        if poll_fds.is_empty() {
            break;
        }
        #[allow(unsafe_code)]
        unsafe {
            let _ = libc::poll(
                poll_fds.as_mut_ptr(),
                poll_fds.len() as libc::nfds_t,
                user_shell_poll_timeout_ms(drain_deadline),
            );
        }
    }

    let status_note = if timed_out {
        Some(format!(
            "command killed after {}s timeout",
            timeout.as_secs()
        ))
    } else if cancelled {
        Some("command cancelled".to_owned())
    } else if wait_failed {
        Some("wait failed".to_owned())
    } else {
        None
    };
    capture.finish(
        cmd,
        status_note,
        process_facts(status.as_ref(), timed_out, cancelled),
        tx,
    );
}

#[cfg(not(unix))]
fn dispatch_user_shell_command_blocking(
    cmd: tau_proto::UiShellCommand,
    mut process: ShellProcess,
    timeout: path_std_time::Duration,
    tx: &Output,
    cancel_rx: mpsc::Receiver<()>,
) {
    use std::io::Read;

    fn pump<R: Read + Send + 'static>(
        mut pipe: R,
        stream: tau_proto::ShellStream,
        command_id: tau_proto::ShellCommandId,
        target_agent_id: Option<tau_proto::AgentId>,
        tx: Output,
        capture: std::sync::Arc<std::sync::Mutex<UserCapture>>,
        stop: std::sync::Arc<path_std_sync::atomic::AtomicBool>,
        done_tx: mpsc::Sender<()>,
    ) {
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut capture = capture.lock().unwrap_or_else(|e| e.into_inner());
                        if stop.load(path_std_sync_atomic::Ordering::SeqCst) {
                            break;
                        }
                        if let Some(chunk) = capture.observe_bytes(stream, &buf[..n]) {
                            let _ = tx.send(HarnessInputMessage::emit(
                                Event::ShellCommandProgressReported(
                                    tau_proto::ShellCommandProgress {
                                        command_id: command_id.clone(),
                                        stream,
                                        chunk,
                                        target_agent_id: target_agent_id.clone(),
                                    },
                                ),
                            ));
                        }
                    }
                }
            }
            let _ = done_tx.send(());
        });
    }

    let stdout_pipe = process.stdout.take();
    let stderr_pipe = process.stderr.take();
    let capture = path_std_sync::Arc::new(path_std_sync::Mutex::new(UserCapture::new(
        cmd.include_in_context,
    )));
    let stop_pipe_readers = path_std_sync::Arc::new(path_std_sync_atomic::AtomicBool::new(false));
    let (pipe_done_tx, pipe_done_rx) = mpsc::channel();
    if let Some(p) = stdout_pipe {
        pump(
            p,
            tau_proto::ShellStream::Stdout,
            cmd.command_id.clone(),
            cmd.target_agent_id.clone(),
            tx.clone(),
            path_std_sync::Arc::clone(&capture),
            path_std_sync::Arc::clone(&stop_pipe_readers),
            pipe_done_tx.clone(),
        );
    } else {
        let _ = pipe_done_tx.send(());
    }
    if let Some(p) = stderr_pipe {
        pump(
            p,
            tau_proto::ShellStream::Stderr,
            cmd.command_id.clone(),
            cmd.target_agent_id.clone(),
            tx.clone(),
            path_std_sync::Arc::clone(&capture),
            path_std_sync::Arc::clone(&stop_pipe_readers),
            pipe_done_tx,
        );
    } else {
        let _ = pipe_done_tx.send(());
    }

    let child_wait = NonUnixChildWait::start(&process.child, Some(timeout), Some(cancel_rx));
    let pid = process.child.id();
    debug!(
        pid,
        timeout_ms = timeout.as_millis(),
        "waiting for user shell child"
    );
    let child_event = child_wait.recv();
    let deadline_elapsed = matches!(child_event, NonUnixChildEvent::TimedOut);
    let (status, status_note, cancelled) = match child_event {
        NonUnixChildEvent::Exited => (process.child.wait().ok(), None, false),
        NonUnixChildEvent::Cancelled => match process.child.try_wait() {
            Ok(Some(status)) => (Some(status), None, false),
            _ => {
                let _ = process.child.kill();
                (
                    process.child.wait().ok(),
                    Some("command cancelled".to_owned()),
                    true,
                )
            }
        },
        NonUnixChildEvent::TimedOut => match process.child.try_wait() {
            Ok(Some(status)) => (Some(status), None, false),
            _ => {
                let _ = process.child.kill();
                (
                    process.child.wait().ok(),
                    Some(format!(
                        "command killed after {}s timeout",
                        timeout.as_secs()
                    )),
                    true,
                )
            }
        },
        NonUnixChildEvent::WaitFailed => {
            let _ = process.child.kill();
            (
                process.child.wait().ok(),
                Some("wait failed".to_owned()),
                false,
            )
        }
    };
    child_wait.join_exit_and_timeout_watchers();
    drain_nonunix_pipe_captures(&pipe_done_rx, NON_UNIX_PIPE_CAPTURE_COUNT);
    let capture = {
        let mut capture = capture.lock().unwrap_or_else(|e| e.into_inner());
        stop_pipe_readers.store(true, path_std_sync_atomic::Ordering::SeqCst);
        std::mem::take(&mut *capture)
    };
    capture.finish(
        cmd,
        status_note,
        process_facts(
            status.as_ref(),
            cancelled && deadline_elapsed,
            cancelled && !deadline_elapsed,
        ),
        tx,
    );
}

const SHELL_WAIT_READ_CHUNK_BYTES: usize = 8192;
#[cfg(unix)]
const SHELL_WAIT_DRAIN_AFTER_DONE: std::time::Duration = path_std_time::Duration::from_millis(50);
#[cfg(not(unix))]
const NON_UNIX_PIPE_DRAIN_AFTER_DONE: std::time::Duration =
    path_std_time::Duration::from_millis(50);
#[cfg(not(unix))]
const NON_UNIX_PIPE_CAPTURE_COUNT: usize = 2;

#[cfg(unix)]
fn shell_wait_set_nonblocking(fd: path_std_os::fd::RawFd) {
    #[allow(unsafe_code)]
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if 0 <= flags {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(unix)]
fn shell_wait_read_available<R: std::io::Read>(
    pipe: &mut Option<R>,
    stream: OutputStream,
    capture: &mut CapturedOutput,
) {
    let Some(pipe_ref) = pipe.as_mut() else {
        return;
    };

    let mut close_pipe = false;
    let mut buf = [0u8; SHELL_WAIT_READ_CHUNK_BYTES];
    // A continuously readable stream must yield to the other stream and to
    // lifecycle and deadline checks. Poll will report unread data again.
    for _ in 0..SHELL_READ_ATTEMPTS_PER_PASS {
        match pipe_ref.read(&mut buf) {
            Ok(0) => {
                close_pipe = true;
                break;
            }
            Ok(n) => capture.push_bytes(stream, &buf[..n]),
            Err(error) if error.kind() == path_std_io::ErrorKind::WouldBlock => break,
            Err(_) => {
                close_pipe = true;
                break;
            }
        }
    }
    if close_pipe {
        *pipe = None;
    }
}

#[cfg(unix)]
enum ShellWaitEvent {
    Exited(std::process::ExitStatus),
    WaitFailed,
    Cancelled,
}

#[cfg(unix)]
fn shell_wait_apply_event(
    event: ShellWaitEvent,
    status: &mut Option<std::process::ExitStatus>,
) -> bool {
    match event {
        ShellWaitEvent::Exited(received) => {
            *status = Some(received);
            true
        }
        ShellWaitEvent::WaitFailed => {
            *status = None;
            true
        }
        ShellWaitEvent::Cancelled => false,
    }
}

#[cfg(unix)]
fn shell_wait_collect_status(
    event_rx: &mpsc::Receiver<ShellWaitEvent>,
    status: &mut Option<std::process::ExitStatus>,
) -> bool {
    use std::sync::mpsc::TryRecvError;

    if status.is_some() {
        return true;
    }
    match event_rx.try_recv() {
        Ok(event) => shell_wait_apply_event(event, status),
        Err(TryRecvError::Empty) => false,
        Err(TryRecvError::Disconnected) => true,
    }
}

#[cfg(unix)]
fn shell_wait_recv_event_until(
    event_rx: &mpsc::Receiver<ShellWaitEvent>,
    deadline: Option<std::time::Instant>,
) -> Option<ShellWaitEvent> {
    match deadline {
        Some(deadline) => event_rx
            .recv_timeout(deadline.saturating_duration_since(path_std_time::Instant::now()))
            .ok(),
        None => event_rx.recv().ok(),
    }
}

#[cfg(unix)]
fn shell_wait_poll_timeout_ms(deadline: std::time::Instant) -> i32 {
    let now = path_std_time::Instant::now();
    if deadline <= now {
        return 0;
    }
    let remaining = deadline - now;
    i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX)
}

#[cfg(unix)]
fn shell_wait_dup_owned_fd(fd: &path_std_os::fd::OwnedFd) -> Option<path_std_os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    #[allow(unsafe_code)]
    let duplicated = unsafe { libc::dup(fd.as_raw_fd()) };
    if duplicated < 0 {
        return None;
    }
    #[allow(unsafe_code)]
    unsafe {
        Some(OwnedFd::from_raw_fd(duplicated))
    }
}

#[cfg(unix)]
fn shell_wait_write_wake_byte(fd: &path_std_os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;

    let byte = [1u8];
    loop {
        #[allow(unsafe_code)]
        let written = unsafe {
            libc::write(
                fd.as_raw_fd(),
                byte.as_ptr().cast::<libc::c_void>(),
                byte.len(),
            )
        };
        if 0 <= written
            || path_std_io::Error::last_os_error().kind() != path_std_io::ErrorKind::Interrupted
        {
            break;
        }
    }
}

#[cfg(unix)]
fn shell_wait_drain_wake_fd(wake_read: &path_std_os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;

    let mut buf = [0u8; 16];
    loop {
        #[allow(unsafe_code)]
        let n = unsafe {
            libc::read(
                wake_read.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if 0 < n {
            continue;
        }
        break;
    }
}

#[cfg(unix)]
fn shell_wait_poll_fds_until(fds: &mut [libc::pollfd], deadline: Option<std::time::Instant>) {
    #[allow(unsafe_code)]
    unsafe {
        let _ = libc::poll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            deadline.map_or(-1, shell_wait_poll_timeout_ms),
        );
    }
}

#[cfg(unix)]
struct ShellWaitWakePipe {
    /// Read side observed by the foreground polling loop.
    read: path_std_os::fd::OwnedFd,
    /// Write side used by the child waiter thread.
    write: path_std_os::fd::OwnedFd,
}

#[cfg(unix)]
impl ShellWaitWakePipe {
    fn open() -> Option<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let mut wake_fds = [0; 2];
        #[allow(unsafe_code)]
        let wake_pipe_ok = unsafe { libc::pipe(wake_fds.as_mut_ptr()) == 0 };
        if !wake_pipe_ok {
            return None;
        }

        #[allow(unsafe_code)]
        let (read, write) = unsafe {
            (
                OwnedFd::from_raw_fd(wake_fds[0]),
                OwnedFd::from_raw_fd(wake_fds[1]),
            )
        };
        shell_wait_set_nonblocking(read.as_raw_fd());
        Some(Self { read, write })
    }
}

#[cfg(unix)]
enum ShellWaitPoll {
    Continue,
    Finished,
    Cancelled,
}

#[cfg(unix)]
struct ShellWaitState {
    /// Child process id used as process-group id for termination.
    pid: u32,
    /// Nonblocking stdout endpoint owned by the foreground wait loop.
    stdout_pipe: Option<ShellStdout>,
    /// Nonblocking stderr endpoint owned by the foreground wait loop.
    stderr_pipe: Option<ShellStderr>,
    /// PTY user guards retained across child pre-exec on supported targets.
    #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
    output_users: Option<[std::fs::File; 2]>,
    /// Wake fd signalled when the child exits or cancellation arrives.
    wake_read: Option<path_std_os::fd::OwnedFd>,
    /// Receiver for child-exit and cancellation events.
    event_rx: mpsc::Receiver<ShellWaitEvent>,
    /// Cross-thread cancellation flag set by the cancellation waiter.
    cancelled_by_request: std::sync::Arc<path_std_sync::atomic::AtomicBool>,
    /// Bounded test notification at a closed-output poll boundary.
    #[cfg(test)]
    closed_output_poll: Option<mpsc::SyncSender<()>>,
}

#[cfg(unix)]
impl ShellWaitState {
    fn start(
        process: ShellProcess,
        cancel_rx: Option<mpsc::Receiver<()>>,
        lifecycle_wake: Option<path_std_task::Waker>,
    ) -> Self {
        let wake_pipe = if lifecycle_wake.is_some() {
            None
        } else {
            ShellWaitWakePipe::open()
        };
        Self::start_with_wake_pipe(process, cancel_rx, lifecycle_wake, wake_pipe)
    }

    fn start_with_wake_pipe(
        mut process: ShellProcess,
        cancel_rx: Option<mpsc::Receiver<()>>,
        lifecycle_wake: Option<path_std_task::Waker>,
        wake_pipe: Option<ShellWaitWakePipe>,
    ) -> Self {
        use std::os::fd::AsRawFd;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let pid = process.child.id();
        debug!(
            pid,
            cancel_enabled = cancel_rx.is_some(),
            "starting shell wait state"
        );

        let stdout_pipe = process.stdout.take();
        let stderr_pipe = process.stderr.take();
        if let Some(pipe) = stdout_pipe.as_ref() {
            shell_wait_set_nonblocking(pipe.as_raw_fd());
        }
        if let Some(pipe) = stderr_pipe.as_ref() {
            shell_wait_set_nonblocking(pipe.as_raw_fd());
        }

        let cancel_wake_write = wake_pipe
            .as_ref()
            .and_then(|wake_pipe| shell_wait_dup_owned_fd(&wake_pipe.write));
        let waiter_wake_read = wake_pipe
            .as_ref()
            .and_then(|wake_pipe| shell_wait_dup_owned_fd(&wake_pipe.read));
        let (event_tx, event_rx) = mpsc::channel::<ShellWaitEvent>();
        let cancelled_by_request = Arc::new(AtomicBool::new(false));
        spawn_shell_cancel_waiter(
            pid,
            cancel_rx,
            Arc::clone(&cancelled_by_request),
            cancel_wake_write,
            event_tx.clone(),
            lifecycle_wake.clone(),
        );

        let (wake_read, wake_write) = wake_pipe
            .map(|wake_pipe| (Some(wake_pipe.read), Some(wake_pipe.write)))
            .unwrap_or((None, None));
        spawn_shell_child_waiter(
            pid,
            process.child,
            wake_write,
            waiter_wake_read,
            event_tx,
            lifecycle_wake,
        );
        Self {
            pid,
            stdout_pipe,
            stderr_pipe,
            #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
            output_users: process.output_users,
            wake_read,
            event_rx,
            cancelled_by_request,
            #[cfg(test)]
            closed_output_poll: None,
        }
    }

    fn wait(mut self, mut output: CapturedOutput) -> WaitResult {
        debug!(pid = self.pid, "waiting for shell child");
        let mut status = None;
        let mut cancelled = false;

        loop {
            match self.poll_until_terminal(&mut output, &mut status) {
                ShellWaitPoll::Continue => {}
                ShellWaitPoll::Finished => break,
                ShellWaitPoll::Cancelled => {
                    cancelled = true;
                    break;
                }
            }
        }

        #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
        drop(self.output_users.take());
        self.drain_after_terminal(&mut output, &mut status);
        output.finish();
        debug!(pid = self.pid, status = ?status, cancelled, "shell wait completed");
        wait_result_from_parts(status, false, cancelled, output)
    }

    fn poll_until_terminal(
        &mut self,
        output: &mut CapturedOutput,
        status: &mut Option<std::process::ExitStatus>,
    ) -> ShellWaitPoll {
        use std::sync::atomic::Ordering;

        if let Some(stream) = output.stream.as_ref() {
            stream.drain_wake();
        }
        self.read_available_output(output);
        if shell_wait_collect_status(&self.event_rx, status) {
            debug!(pid = self.pid, status = ?status, "shell wait loop observed child status");
            return ShellWaitPoll::Finished;
        }
        if self.cancelled_by_request.load(Ordering::SeqCst) {
            debug!(
                pid = self.pid,
                "shell wait loop observed cancellation; killing process group"
            );
            kill_process_group_by_pid(self.pid);
            return ShellWaitPoll::Cancelled;
        }

        let now = path_std_time::Instant::now();
        if let Some(stream) = output.stream.as_mut() {
            stream.poll(now);
        }
        let wake_deadline = output
            .stream
            .as_ref()
            .and_then(OutputStreamCapture::deadline);
        if let Some(event) = self.wait_for_io_or_wake(wake_deadline, output) {
            match event {
                ShellWaitEvent::Exited(received) => {
                    *status = Some(received);
                    debug!(pid = self.pid, status = ?status, "shell wait loop observed child status");
                    return ShellWaitPoll::Finished;
                }
                ShellWaitEvent::WaitFailed => {
                    *status = None;
                    debug!(pid = self.pid, status = ?status, "shell wait loop observed child status");
                    return ShellWaitPoll::Finished;
                }
                ShellWaitEvent::Cancelled => {
                    debug!(
                        pid = self.pid,
                        "shell wait loop observed cancellation; killing process group"
                    );
                    kill_process_group_by_pid(self.pid);
                    return ShellWaitPoll::Cancelled;
                }
            }
        }
        ShellWaitPoll::Continue
    }

    fn drain_after_terminal(
        &mut self,
        output: &mut CapturedOutput,
        status: &mut Option<std::process::ExitStatus>,
    ) {
        let drain_deadline = path_std_time::Instant::now() + SHELL_WAIT_DRAIN_AFTER_DONE;
        loop {
            self.read_available_output(output);
            let _ = shell_wait_collect_status(&self.event_rx, status);
            if self.stdout_pipe.is_none() && self.stderr_pipe.is_none() {
                trace!(pid = self.pid, "shell output drain completed");
                break;
            }
            if drain_deadline <= path_std_time::Instant::now() {
                trace!(pid = self.pid, "shell output drain deadline reached");
                break;
            }

            let mut poll_fds = self.output_poll_fds();
            if poll_fds.is_empty() {
                break;
            }
            shell_wait_poll_fds_until(&mut poll_fds, Some(drain_deadline));
        }
    }

    fn read_available_output(&mut self, output: &mut CapturedOutput) {
        shell_wait_read_available(&mut self.stdout_pipe, OutputStream::Stdout, output);
        shell_wait_read_available(&mut self.stderr_pipe, OutputStream::Stderr, output);
    }

    fn wait_for_io_or_wake(
        &self,
        deadline: Option<std::time::Instant>,
        output: &CapturedOutput,
    ) -> Option<ShellWaitEvent> {
        let mut poll_fds = self.output_and_wake_poll_fds();
        if let Some(stream) = output.stream.as_ref() {
            poll_fds.push(libc::pollfd {
                fd: stream.capacity_fd(),
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            });
        }
        if poll_fds.is_empty() {
            return shell_wait_recv_event_until(&self.event_rx, deadline);
        }

        #[cfg(test)]
        if self.stdout_pipe.is_none()
            && self.stderr_pipe.is_none()
            && let Some(notify) = &self.closed_output_poll
        {
            let _ = notify.try_send(());
        }
        shell_wait_poll_fds_until(&mut poll_fds, deadline);
        if let Some(wake_read) = self.wake_read.as_ref() {
            shell_wait_drain_wake_fd(wake_read);
        }
        None
    }

    fn output_poll_fds(&self) -> Vec<libc::pollfd> {
        use std::os::fd::AsRawFd;

        let mut poll_fds = Vec::new();
        if let Some(pipe) = self.stdout_pipe.as_ref() {
            poll_fds.push(libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            });
        }
        if let Some(pipe) = self.stderr_pipe.as_ref() {
            poll_fds.push(libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            });
        }
        poll_fds
    }

    fn output_and_wake_poll_fds(&self) -> Vec<libc::pollfd> {
        use std::os::fd::AsRawFd;

        let mut poll_fds = self.output_poll_fds();
        if let Some(wake_read) = self.wake_read.as_ref() {
            poll_fds.push(libc::pollfd {
                fd: wake_read.as_raw_fd(),
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            });
        }
        poll_fds
    }
}

#[cfg(unix)]
fn spawn_shell_cancel_waiter(
    pid: u32,
    cancel_rx: Option<mpsc::Receiver<()>>,
    cancelled_by_request: std::sync::Arc<path_std_sync::atomic::AtomicBool>,
    cancel_wake_write: Option<path_std_os::fd::OwnedFd>,
    event_tx: mpsc::Sender<ShellWaitEvent>,
    lifecycle_wake: Option<path_std_task::Waker>,
) {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    let Some(cancel_rx) = cancel_rx else {
        return;
    };
    let cancelled_by_request = Arc::clone(&cancelled_by_request);
    std::thread::spawn(move || {
        if cancel_rx.recv().is_ok() {
            debug!(pid, "shell cancellation signal received");
            cancelled_by_request.store(true, Ordering::SeqCst);
            let _ = event_tx.send(ShellWaitEvent::Cancelled);
            if let Some(wake) = lifecycle_wake {
                wake.wake();
            }
            if let Some(cancel_wake_write) = cancel_wake_write {
                trace!(pid, "waking shell wait loop after cancellation");
                shell_wait_write_wake_byte(&cancel_wake_write);
            }
        }
    });
}

#[cfg(unix)]
fn spawn_shell_child_waiter(
    pid: u32,
    mut child: std::process::Child,
    wake_write: Option<path_std_os::fd::OwnedFd>,
    waiter_wake_read: Option<path_std_os::fd::OwnedFd>,
    event_tx: mpsc::Sender<ShellWaitEvent>,
    lifecycle_wake: Option<path_std_task::Waker>,
) {
    let _waiter = std::thread::spawn(move || {
        // Keep a duplicate read end alive until the waiter publishes status and
        // writes the final wake byte. Otherwise a foreground loop that returns
        // early after timeout/cancellation could drop the last reader first,
        // turning this best-effort wake into an avoidable no-reader write.
        let _wake_read_guard = waiter_wake_read;
        let status = child.wait();
        debug!(pid, status = ?status, "shell child waiter finished");
        match status {
            Ok(status) => {
                let _ = event_tx.send(ShellWaitEvent::Exited(status));
            }
            Err(_) => {
                let _ = event_tx.send(ShellWaitEvent::WaitFailed);
            }
        }
        if let Some(wake) = lifecycle_wake {
            wake.wake();
        }
        if let Some(wake_write) = wake_write {
            shell_wait_write_wake_byte(&wake_write);
        }
    });
}

#[cfg(unix)]
fn wait_for_command_stream(
    child: ShellProcess,
    cancel_rx: Option<mpsc::Receiver<()>>,
    output: CapturedOutput,
) -> WaitResult {
    // On Unix the shell tool must not wait for stdout/stderr EOF: background
    // or detached descendants can retain output endpoints long after the
    // foreground shell exits or is killed. The wait state therefore polls
    // nonblocking outputs and an internal child-exit wake pipe together, then
    // returns after foreground exit or cancellation with only a brief
    // nonblocking drain.
    let lifecycle_wake = output
        .stream
        .as_ref()
        .map(OutputStreamCapture::lifecycle_waker);
    ShellWaitState::start(child, cancel_rx, lifecycle_wake).wait(output)
}

/// Wait for a child process or effective cancellation, preserving available
/// output.
///
/// Non-Unix waits for child/cancel events without fixed polling and
/// performs only a bounded drain after the child reaches a terminal state.
#[cfg(not(unix))]
fn wait_for_command_stream(
    mut process: ShellProcess,
    cancel_rx: Option<mpsc::Receiver<()>>,
    output: CapturedOutput,
) -> WaitResult {
    let stdout_pipe = process.stdout.take();
    let stderr_pipe = process.stderr.take();

    let output = path_std_sync::Arc::new(path_std_sync::Mutex::new(output));
    let stop_pipe_readers = path_std_sync::Arc::new(path_std_sync_atomic::AtomicBool::new(false));
    let child_wait = NonUnixChildWait::start(&process.child, None, cancel_rx);
    if let Some(stream) = output
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .stream
        .as_ref()
    {
        stream.set_capacity_waker(path_std_task::Waker::from(path_std_sync::Arc::new(
            child_wait.output_wake.clone(),
        )));
    }
    let pipe_done_rx = spawn_nonunix_shell_pipe_captures(
        stdout_pipe,
        stderr_pipe,
        &output,
        &stop_pipe_readers,
        &child_wait.output_wake,
    );

    let mut timed_out = false;
    let mut cancelled = false;
    let status = match child_wait.recv_with_output(&output) {
        NonUnixChildEvent::Exited => process.child.wait().ok(),
        NonUnixChildEvent::Cancelled => match process.child.try_wait() {
            Ok(Some(status)) => Some(status),
            _ => {
                cancelled = true;
                let _ = process.child.kill();
                process.child.wait().ok()
            }
        },
        NonUnixChildEvent::TimedOut => match process.child.try_wait() {
            Ok(Some(status)) => Some(status),
            _ => {
                timed_out = true;
                let _ = process.child.kill();
                process.child.wait().ok()
            }
        },
        NonUnixChildEvent::WaitFailed => {
            let _ = process.child.kill();
            process.child.wait().ok()
        }
    };
    child_wait.join_exit_and_timeout_watchers();
    drain_nonunix_pipe_captures(&pipe_done_rx, NON_UNIX_PIPE_CAPTURE_COUNT);
    stop_pipe_readers.store(true, path_std_sync_atomic::Ordering::SeqCst);

    let mut output = std::mem::take(&mut *output.lock().unwrap_or_else(|error| error.into_inner()));
    output.finish();
    wait_result_from_parts(status, timed_out, cancelled, output)
}

#[cfg(not(unix))]
fn spawn_nonunix_shell_pipe_captures(
    stdout_pipe: Option<impl std::io::Read + Send + 'static>,
    stderr_pipe: Option<impl std::io::Read + Send + 'static>,
    output: &std::sync::Arc<std::sync::Mutex<CapturedOutput>>,
    stop: &std::sync::Arc<path_std_sync::atomic::AtomicBool>,
    wake: &NonUnixOutputWake,
) -> mpsc::Receiver<()> {
    let (done_tx, done_rx) = mpsc::channel();
    spawn_nonunix_shell_pipe_capture(
        stdout_pipe,
        OutputStream::Stdout,
        path_std_sync::Arc::clone(output),
        path_std_sync::Arc::clone(stop),
        done_tx.clone(),
        wake.clone(),
    );
    spawn_nonunix_shell_pipe_capture(
        stderr_pipe,
        OutputStream::Stderr,
        path_std_sync::Arc::clone(output),
        path_std_sync::Arc::clone(stop),
        done_tx,
        wake.clone(),
    );
    done_rx
}

#[cfg(not(unix))]
fn spawn_nonunix_shell_pipe_capture(
    pipe: Option<impl std::io::Read + Send + 'static>,
    stream: OutputStream,
    output: std::sync::Arc<std::sync::Mutex<CapturedOutput>>,
    stop: std::sync::Arc<path_std_sync::atomic::AtomicBool>,
    done_tx: mpsc::Sender<()>,
    wake: NonUnixOutputWake,
) {
    let Some(mut pipe) = pipe else {
        let _ = done_tx.send(());
        return;
    };
    std::thread::spawn(move || {
        let mut buf = [0u8; SHELL_WAIT_READ_CHUNK_BYTES];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut capture = output.lock().unwrap_or_else(|error| error.into_inner());
                    if stop.load(path_std_sync_atomic::Ordering::SeqCst) {
                        break;
                    }
                    capture.push_bytes(stream, &buf[..n]);
                    drop(capture);
                    wake.notify();
                }
            }
        }
        let _ = done_tx.send(());
    });
}

#[cfg(not(unix))]
fn drain_nonunix_pipe_captures(done_rx: &mpsc::Receiver<()>, pipe_count: usize) {
    let deadline = path_std_time::Instant::now() + NON_UNIX_PIPE_DRAIN_AFTER_DONE;
    let mut closed = 0;
    while closed < pipe_count {
        let now = path_std_time::Instant::now();
        if deadline <= now {
            break;
        }
        match done_rx.recv_timeout(deadline - now) {
            Ok(()) => closed += 1,
            Err(mpsc::RecvTimeoutError::Timeout) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
        }
    }
}

#[cfg(not(unix))]
enum NonUnixChildEvent {
    Exited,
    Cancelled,
    TimedOut,
    WaitFailed,
}

#[cfg(not(unix))]
enum NonUnixWaitEvent {
    Child(NonUnixChildEvent),
    OutputReady,
}

/// Coalesce activity notifications independently of output volume. Pipe readers
/// never wait for the coordinator to consume a notification.
#[cfg(not(unix))]
#[derive(Clone)]
struct NonUnixOutputWake {
    /// Coordinator channel shared with process-lifecycle notifications.
    tx: mpsc::Sender<NonUnixWaitEvent>,
    /// Whether an unconsumed output wake already occupies that channel.
    pending: path_std_sync::Arc<path_std_sync_atomic::AtomicBool>,
}

#[cfg(not(unix))]
impl NonUnixOutputWake {
    fn notify(&self) {
        if !self
            .pending
            .swap(true, path_std_sync_atomic::Ordering::SeqCst)
        {
            let _ = self.tx.send(NonUnixWaitEvent::OutputReady);
        }
    }
}

#[cfg(not(unix))]
impl path_std_task::Wake for NonUnixOutputWake {
    fn wake(self: path_std_sync::Arc<Self>) {
        self.notify();
    }
}

#[cfg(not(unix))]
// Coordinates non-Unix process completion without taking ownership of `Child`.
// The foreground caller keeps the only `Child`, so it can call `kill()` and
// `wait()` on cancellation or timeout. Watchers only report child-exit,
// cancellation, and deadline events; the cancel watcher is intentionally
// detached because `std::sync::mpsc::Receiver` cannot be woken by the stopper
// channel used for the timeout watcher.
struct NonUnixChildWait {
    event_rx: mpsc::Receiver<NonUnixWaitEvent>,
    output_wake: NonUnixOutputWake,
    exit_handle: std::thread::JoinHandle<()>,
    timeout_stop_tx: mpsc::Sender<()>,
    timeout_handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(not(unix))]
impl NonUnixChildWait {
    fn start(
        child: &std::process::Child,
        timeout: Option<std::time::Duration>,
        cancel_rx: Option<mpsc::Receiver<()>>,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        let (timeout_stop_tx, timeout_stop_rx) = mpsc::channel();
        let exit_handle = Self::spawn_exit_watcher(child, event_tx.clone());
        let timeout_handle = timeout.map(|timeout| {
            std::thread::spawn({
                let event_tx = event_tx.clone();
                move || match timeout_stop_rx.recv_timeout(timeout) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let _ = event_tx.send(NonUnixWaitEvent::Child(NonUnixChildEvent::TimedOut));
                    }
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
                }
            })
        });
        let output_wake = NonUnixOutputWake {
            tx: event_tx.clone(),
            pending: path_std_sync::Arc::new(path_std_sync_atomic::AtomicBool::new(false)),
        };
        if let Some(cancel_rx) = cancel_rx {
            let _cancel_handle = std::thread::spawn(move || {
                if cancel_rx.recv().is_ok() {
                    let _ = event_tx.send(NonUnixWaitEvent::Child(NonUnixChildEvent::Cancelled));
                }
            });
        }

        Self {
            event_rx,
            output_wake,
            exit_handle,
            timeout_stop_tx,
            timeout_handle,
        }
    }

    fn recv(&self) -> NonUnixChildEvent {
        loop {
            match self.event_rx.recv() {
                Ok(NonUnixWaitEvent::Child(event)) => return event,
                Ok(NonUnixWaitEvent::OutputReady) => {}
                Err(_) => return NonUnixChildEvent::WaitFailed,
            }
        }
    }

    fn recv_with_output(&self, output: &path_std_sync::Mutex<CapturedOutput>) -> NonUnixChildEvent {
        loop {
            // Terminal activity wins over a due timer. There is at most one
            // queued output notification, not one per read.
            while let Ok(event) = self.event_rx.try_recv() {
                if let NonUnixWaitEvent::Child(event) = event {
                    return event;
                }
            }
            self.output_wake
                .pending
                .store(false, path_std_sync_atomic::Ordering::SeqCst);
            let deadline = {
                let mut output = output.lock().unwrap_or_else(|error| error.into_inner());
                output.stream.as_mut().and_then(|stream| {
                    stream.poll(path_std_time::Instant::now());
                    stream.deadline()
                })
            };
            let event = match deadline {
                Some(deadline) => self.event_rx.recv_timeout(
                    deadline.saturating_duration_since(path_std_time::Instant::now()),
                ),
                None => self
                    .event_rx
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            match event {
                Ok(NonUnixWaitEvent::Child(event)) => return event,
                Ok(NonUnixWaitEvent::OutputReady) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return NonUnixChildEvent::WaitFailed,
            }
        }
    }

    fn join_exit_and_timeout_watchers(self) {
        let _ = self.timeout_stop_tx.send(());
        if let Some(handle) = self.timeout_handle {
            let _ = handle.join();
        }
        let _ = self.exit_handle.join();
    }

    #[cfg(windows)]
    fn spawn_exit_watcher(
        child: &std::process::Child,
        event_tx: mpsc::Sender<NonUnixWaitEvent>,
    ) -> std::thread::JoinHandle<()> {
        use std::os::windows::io::AsRawHandle;

        const INFINITE: u32 = u32::MAX;
        const WAIT_FAILED: u32 = u32::MAX;

        // SAFETY: the raw process handle is borrowed from `Child`; the caller
        // keeps the `Child` alive and joins this watcher before dropping it.
        #[allow(unsafe_code)]
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
        }

        let handle = child.as_raw_handle() as usize;
        std::thread::spawn(move || {
            // SAFETY: `handle` is a borrowed process handle that remains valid
            // until this watcher is joined before the owning `Child` is
            // dropped.
            #[allow(unsafe_code)]
            unsafe {
                let result = WaitForSingleObject(handle as *mut std::ffi::c_void, INFINITE);
                let event = if result == WAIT_FAILED {
                    NonUnixChildEvent::WaitFailed
                } else {
                    NonUnixChildEvent::Exited
                };
                let _ = event_tx.send(NonUnixWaitEvent::Child(event));
            }
        })
    }

    #[cfg(all(not(unix), not(windows)))]
    fn spawn_exit_watcher(
        _child: &std::process::Child,
        event_tx: mpsc::Sender<NonUnixWaitEvent>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let _ = event_tx.send(NonUnixWaitEvent::Child(NonUnixChildEvent::WaitFailed));
        })
    }
}

#[cfg(unix)]
fn exit_status_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;

    status.signal()
}

#[cfg(not(unix))]
fn exit_status_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

#[cfg(unix)]
fn kill_process_group_by_pid(pid: u32) {
    #[allow(unsafe_code)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

fn process_facts(
    status: Option<&std::process::ExitStatus>,
    timed_out: bool,
    cancelled: bool,
) -> ShellProcessFacts {
    let code = status.and_then(|s| s.code());
    let signal = status.and_then(exit_status_signal);
    let reason = if cancelled {
        ShellTerminationReason::Canceled
    } else if timed_out {
        ShellTerminationReason::Timeout
    } else if signal.is_some() {
        ShellTerminationReason::Signal
    } else if code.is_some() {
        ShellTerminationReason::Exit
    } else {
        ShellTerminationReason::Unknown
    };
    ShellProcessFacts::new(reason, code, signal).expect("valid platform exit observations")
}

fn wait_result_from_parts(
    status: Option<std::process::ExitStatus>,
    timed_out: bool,
    cancelled: bool,
    output: CapturedOutput,
) -> WaitResult {
    let facts = process_facts(status.as_ref(), timed_out, cancelled);
    let status_code = facts.exit_code();
    let signal = facts.signal();
    let termination_reason = facts.reason();

    let had_invalid_utf8 = output.stdout.had_invalid_utf8 || output.stderr.had_invalid_utf8;
    WaitResult {
        status_code,
        signal,
        output,
        had_invalid_utf8,
        timed_out,
        cancelled,
        termination_reason,
    }
}

struct WaitResult {
    status_code: Option<i32>,
    signal: Option<i32>,
    output: CapturedOutput,
    had_invalid_utf8: bool,
    timed_out: bool,
    cancelled: bool,
    termination_reason: ShellTerminationReason,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    fn prefix(self) -> &'static str {
        match self {
            Self::Stdout => "out",
            Self::Stderr => "err",
        }
    }
}

struct OutputLine {
    stream: OutputStream,
    content: OutputContent,
}

#[derive(Clone)]
enum OutputContent {
    Text {
        text: String,
        ending: Option<LineEndingKind>,
    },
    InvalidUtf8 {
        text: String,
        ending: Option<LineEndingKind>,
    },
    Truncated {
        invalid_utf8: bool,
        ending: Option<LineEndingKind>,
        original_text_bytes: usize,
        retained_prefix: String,
    },
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum LineEndingKind {
    Lf,
    Crlf,
    Cr,
}

#[derive(Default)]
struct CapturedOutput {
    /// Incremental model-output capture, independent of aggregate/spool limits.
    stream: Option<OutputStreamCapture>,
    /// Optional split capture before line segmentation and rendering.
    decoded: Option<DecodedCapture>,
    /// Incremental stdout decoder.
    stdout: StreamDecoder,
    /// Incremental stderr decoder.
    stderr: StreamDecoder,
    /// Last observed pipe, used to seal a readable segment before switching
    /// pipes.
    last_stream: Option<OutputStream>,
    /// Leading lines retained for model rendering.
    head_lines: Vec<OutputLine>,
    /// Trailing lines retained for model rendering.
    tail_lines: Vec<OutputLine>,
    /// Complete rendered line count.
    total_lines: usize,
    /// Complete rendered byte count.
    total_bytes: usize,
    /// Whether a line exceeded the saved-output bound.
    saw_truncated_line: bool,
    /// Ordered rendering retained for the artifact.
    saved_output: String,
    /// Whether the artifact rendering is incomplete.
    saved_output_incomplete: bool,
}

impl CapturedOutput {
    /// Seal readable text when observation moves to another pipe, without
    /// treating an incomplete UTF-8 sequence or CR as pipe EOF.
    fn select_stream(&mut self, stream: OutputStream) {
        if let Some(previous) = self.last_stream
            && previous != stream
        {
            let decoder = self.decoder(previous);
            if decoder.has_pending_text() {
                let segment = decoder.take_pending_line(None);
                self.push_line(previous, segment);
            }
        }
        self.last_stream = Some(stream);
    }

    /// Select the independent byte decoder for one observed pipe.
    fn decoder(&mut self, stream: OutputStream) -> &mut StreamDecoder {
        self.decoder_with_capture(stream).0
    }

    /// Borrow one decoder and a sink sharing the capture budget with the other
    /// pipe.
    fn decoder_with_capture(
        &mut self,
        stream: OutputStream,
    ) -> (&mut StreamDecoder, impl FnMut(&str)) {
        let decoder = match stream {
            OutputStream::Stdout => &mut self.stdout,
            OutputStream::Stderr => &mut self.stderr,
        };
        let capture = &mut self.decoded;
        (decoder, move |span| {
            if let Some(capture) = capture {
                capture.push(stream, span);
            }
        })
    }

    fn push_bytes(&mut self, stream: OutputStream, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(capture) = self.stream.as_mut() {
            capture.push(stream, bytes, path_std_time::Instant::now());
        }
        let (decoder, emit) = self.decoder_with_capture(stream);
        let lines = decoder.push_bytes(bytes, emit);
        // An incomplete byte sequence or a lone CR has not produced a visible
        // segment yet. Do not split the other pipe's pending text for it.
        if !lines.is_empty() || decoder.has_pending_text() {
            self.select_stream(stream);
        }
        for line in lines {
            self.push_line(stream, line);
        }
    }

    fn push_line(&mut self, stream: OutputStream, content: OutputContent) {
        let mut line = OutputLine { stream, content };
        let full_line = render_saved_output_line(&line);
        let formatted_len = match &line.content {
            OutputContent::Truncated {
                invalid_utf8,
                ending,
                original_text_bytes,
                ..
            } => {
                let mut markers = Vec::new();
                if *invalid_utf8 {
                    markers.push("invalid-utf8");
                }
                if let Some(marker) = line_ending_marker(*ending) {
                    markers.push(marker);
                }
                format_output_line(
                    stream.prefix(),
                    (!markers.is_empty()).then(|| markers.join(",")).as_deref(),
                    "",
                )
                .len()
                .saturating_add(*original_text_bytes)
            }
            _ => full_line.len(),
        };
        let separator_bytes = usize::from(self.total_lines != 0);
        self.total_bytes += separator_bytes + formatted_len;
        let source_line_truncated = matches!(line.content, OutputContent::Truncated { .. });
        if source_line_truncated {
            self.saw_truncated_line = true;
        }
        if !self.saved_output_incomplete {
            let separator_bytes = usize::from(!self.saved_output.is_empty());
            let remaining = MAX_SAVED_OUTPUT_BYTES.saturating_sub(self.saved_output.len());
            if separator_bytes.saturating_add(full_line.len()) <= remaining {
                if separator_bytes != 0 {
                    self.saved_output.push('\n');
                }
                self.saved_output.push_str(&full_line);
            } else {
                self.saved_output_incomplete = true;
                const MARKER: &str = "...(saved output truncated)";
                let marker_bytes = separator_bytes.saturating_add(MARKER.len());
                if marker_bytes <= remaining {
                    if separator_bytes != 0 {
                        self.saved_output.push('\n');
                    }
                    self.saved_output.push_str(MARKER);
                }
            }
        }
        if source_line_truncated {
            self.saved_output_incomplete = true;
        }
        if MAX_MODEL_SHELL_OUTPUT_BYTES < formatted_len {
            let content = std::mem::replace(
                &mut line.content,
                OutputContent::Text {
                    text: String::new(),
                    ending: None,
                },
            );
            let (invalid_utf8, ending, original_text_bytes) = match content {
                OutputContent::Text { text, ending } => (false, ending, text.len()),
                OutputContent::InvalidUtf8 { text, ending } => (true, ending, text.len()),
                OutputContent::Truncated {
                    invalid_utf8,
                    ending,
                    original_text_bytes,
                    ..
                } => (invalid_utf8, ending, original_text_bytes),
            };
            line.content = OutputContent::Truncated {
                invalid_utf8,
                ending,
                original_text_bytes,
                retained_prefix: String::new(),
            };
        }
        if self.total_lines < MAX_OUTPUT_LINES / 2 {
            self.head_lines.push(line);
        } else {
            self.tail_lines.push(line);
            if MAX_OUTPUT_LINES / 2 < self.tail_lines.len() {
                self.tail_lines.remove(0);
            }
        }
        self.total_lines += 1;
    }

    fn finish(&mut self) {
        // Match streamed finalization: first resolve byte carries for each
        // pipe, then pending CRs. Never flush all of stdout ahead of readable
        // stderr merely because stdout owns an unresolved carry.
        for stream in [OutputStream::Stdout, OutputStream::Stderr] {
            if !self.decoder(stream).pending_utf8.is_empty() {
                self.select_stream(stream);
                let (decoder, emit) = self.decoder_with_capture(stream);
                for line in decoder.finish_utf8(emit) {
                    self.push_line(stream, line);
                }
            }
        }
        for stream in [OutputStream::Stdout, OutputStream::Stderr] {
            if self.decoder(stream).pending_cr {
                self.select_stream(stream);
                let mut lines = Vec::new();
                self.decoder(stream).flush_pending_cr_as_cr(&mut lines);
                for line in lines {
                    self.push_line(stream, line);
                }
            }
        }
        if let Some(stream) = self.last_stream {
            let decoder = self.decoder(stream);
            if decoder.has_pending_text() {
                let line = decoder.take_pending_line(None);
                self.push_line(stream, line);
            }
        }
    }

    fn truncate(&self) -> crate::truncate::Truncated {
        let mut rendered = self
            .head_lines
            .iter()
            .map(render_output_line)
            .collect::<Vec<_>>();
        rendered.extend(self.tail_lines.iter().map(render_output_line));
        let rendered_refs = rendered.iter().map(String::as_str).collect::<Vec<_>>();
        truncate_line_oriented_lines_with_byte_limit(
            rendered_refs.iter().copied(),
            self.total_lines,
            if self.saw_truncated_line {
                self.total_bytes.max(MAX_MODEL_SHELL_OUTPUT_BYTES + 1)
            } else {
                self.total_bytes
            },
            MAX_MODEL_SHELL_OUTPUT_BYTES,
        )
    }
}

#[derive(Default)]
struct StreamDecoder {
    pending_utf8: Vec<u8>,
    pending_line: String,
    pending_line_original_bytes: usize,
    pending_line_invalid: bool,
    pending_line_truncated: bool,
    pending_cr: bool,
    had_invalid_utf8: bool,
}

impl StreamDecoder {
    fn push_bytes(&mut self, bytes: &[u8], mut emit: impl FnMut(&str)) -> Vec<OutputContent> {
        if bytes.is_empty() {
            return Vec::new();
        }

        let mut lines = Vec::new();
        let mut merged;
        let mut remaining = if self.pending_utf8.is_empty() {
            bytes
        } else {
            merged = std::mem::take(&mut self.pending_utf8);
            merged.extend_from_slice(bytes);
            &merged
        };

        loop {
            match std::str::from_utf8(remaining) {
                Ok(valid) => {
                    emit(valid);
                    self.push_str(valid, &mut lines);
                    break;
                }
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    if 0 < valid_up_to {
                        let valid = std::str::from_utf8(&remaining[..valid_up_to]).unwrap_or("");
                        emit(valid);
                        self.push_str(valid, &mut lines);
                    }
                    if let Some(error_len) = error.error_len() {
                        self.push_replacement(&mut lines, &mut emit);
                        remaining = &remaining[valid_up_to + error_len..];
                    } else {
                        self.pending_utf8 = remaining[valid_up_to..].to_vec();
                        break;
                    }
                }
            }
        }
        lines
    }

    /// Replace one invalid source sequence without mistaking literal U+FFFD for
    /// an error.
    fn push_replacement(&mut self, lines: &mut Vec<OutputContent>, emit: &mut impl FnMut(&str)) {
        emit("\u{fffd}");
        self.flush_pending_cr_as_cr(lines);
        self.had_invalid_utf8 = true;
        self.pending_line_invalid = true;
        self.push_char('\u{fffd}');
    }

    fn push_str(&mut self, text: &str, lines: &mut Vec<OutputContent>) {
        for ch in text.chars() {
            if self.pending_cr {
                self.pending_cr = false;
                if ch == '\n' {
                    lines.push(self.take_pending_line(Some(LineEndingKind::Crlf)));
                    continue;
                }
                lines.push(self.take_pending_line(Some(LineEndingKind::Cr)));
            }

            match ch {
                '\r' => self.pending_cr = true,
                '\n' => lines.push(self.take_pending_line(Some(LineEndingKind::Lf))),
                _ => self.push_char(ch),
            }
        }
    }

    fn push_char(&mut self, ch: char) {
        let next_len = self
            .pending_line_original_bytes
            .saturating_add(ch.len_utf8());
        self.pending_line_original_bytes = next_len;
        if self.pending_line_truncated {
            return;
        }
        if MAX_CAPTURED_LINE_BYTES < next_len {
            self.pending_line_truncated = true;
            return;
        }
        self.pending_line.push(ch);
    }
    /// Whether decoded text is ready to become one source segment.
    fn has_pending_text(&self) -> bool {
        !self.pending_line.is_empty() || self.pending_line_invalid || self.pending_line_truncated
    }

    /// Resolve only the incomplete UTF-8 carry. CRs and the final readable
    /// segment are sealed separately in the shared two-pipe finish order.
    fn finish_utf8(&mut self, mut emit: impl FnMut(&str)) -> Vec<OutputContent> {
        let mut lines = Vec::new();
        if !self.pending_utf8.is_empty() {
            self.pending_utf8.clear();
            self.push_replacement(&mut lines, &mut emit);
        }
        lines
    }

    fn flush_pending_cr_as_cr(&mut self, lines: &mut Vec<OutputContent>) {
        if self.pending_cr {
            self.pending_cr = false;
            lines.push(self.take_pending_line(Some(LineEndingKind::Cr)));
        }
    }

    fn take_pending_line(&mut self, ending: Option<LineEndingKind>) -> OutputContent {
        let original_text_bytes = std::mem::take(&mut self.pending_line_original_bytes);
        if std::mem::take(&mut self.pending_line_truncated) {
            let invalid_utf8 = std::mem::take(&mut self.pending_line_invalid);
            return OutputContent::Truncated {
                invalid_utf8,
                ending,
                original_text_bytes,
                retained_prefix: std::mem::take(&mut self.pending_line),
            };
        }
        if std::mem::take(&mut self.pending_line_invalid) {
            OutputContent::InvalidUtf8 {
                text: std::mem::take(&mut self.pending_line),
                ending,
            }
        } else {
            OutputContent::Text {
                text: std::mem::take(&mut self.pending_line),
                ending,
            }
        }
    }
}

fn render_output_line(line: &OutputLine) -> String {
    let prefix = line.stream.prefix();
    match &line.content {
        OutputContent::Text { text, ending } => {
            format_output_line(prefix, line_ending_marker(*ending), text)
        }
        OutputContent::InvalidUtf8 { text, ending } => {
            let mut markers = vec!["invalid-utf8"];
            if let Some(marker) = line_ending_marker(*ending) {
                markers.push(marker);
            }
            format_output_line(prefix, Some(&markers.join(",")), text)
        }
        OutputContent::Truncated {
            invalid_utf8,
            ending,
            ..
        } => {
            let mut markers = Vec::new();
            if *invalid_utf8 {
                markers.push("invalid-utf8");
            }
            if let Some(marker) = line_ending_marker(*ending) {
                markers.push(marker);
            }
            markers.push("truncated");
            format_output_line(prefix, Some(&markers.join(",")), "")
        }
    }
}

fn render_saved_output_line(line: &OutputLine) -> String {
    let mut rendered = render_output_line(line);
    if let OutputContent::Truncated {
        retained_prefix, ..
    } = &line.content
    {
        rendered.push_str(retained_prefix);
    }
    rendered
}

fn line_ending_marker(ending: Option<LineEndingKind>) -> Option<&'static str> {
    match ending {
        Some(LineEndingKind::Lf) => None,
        Some(LineEndingKind::Crlf) => Some("crlf"),
        Some(LineEndingKind::Cr) => Some("cr"),
        None => Some("no_nl"),
    }
}

fn format_output_line(prefix: &str, marker: Option<&str>, content: &str) -> String {
    match marker {
        Some(marker) => format!("{prefix}({marker}) {content}"),
        None => format!("{prefix} {content}"),
    }
}

fn command_display(command: &str) -> (String, Option<ToolUsePayload>) {
    let mut lines = command.lines();
    let first_line = lines.next().unwrap_or_default();
    let args = command_label(command);
    let payload = (lines.next().is_some() || args != first_line).then(|| ToolUsePayload::Text {
        text: command.to_owned(),
    });
    (args, payload)
}

/// Short command identity without retaining a full payload.
pub(super) fn command_label(command: &str) -> String {
    let line = command.trim_start().lines().next().unwrap_or_default();
    const EDGE_CHARS: usize = 20;
    let chars: Vec<char> = line.chars().take(EDGE_CHARS * 2 + 1).collect();
    if chars.len() <= EDGE_CHARS * 2 {
        return super::compact_label(line);
    }

    let head: String = chars.iter().take(EDGE_CHARS).copied().collect();
    let tail: String = line
        .chars()
        .rev()
        .take(EDGE_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    super::compact_label(&format!("{head}┄{tail}"))
}

pub(crate) struct CommandDetails {
    /// Process exit status, when available.
    pub(crate) status: Option<i32>,
    /// Terminating signal, when available.
    pub(crate) signal: Option<i32>,
    /// Approximate duration for slow commands.
    pub(crate) duration_seconds: Option<u64>,
    /// Machine-readable process termination classification.
    pub(crate) termination_reason: ShellTerminationReason,
    /// Complete line count when model output was truncated.
    pub(crate) total_lines: Option<usize>,
    /// Complete byte count when model output was truncated.
    pub(crate) total_bytes: Option<usize>,
    /// Bounded model-visible ordered rendering.
    pub(crate) output: String,
    /// Whether model-visible rendering was truncated.
    pub(crate) truncated: bool,
    /// Whether all captured bytes were valid UTF-8.
    pub(crate) valid_utf8: bool,
    /// Ephemeral artifact metadata for native/final omissions or earlier
    /// batches.
    pub(crate) saved_output: Option<SavedArtifact>,
}

pub(crate) fn command_details_value(details: CommandDetails) -> CborValue {
    command_details_output(details)
        .into_cbor()
        .expect("valid command output")
}

/// Build the same native presentation for tool and operator command results.
fn command_details_output(details: CommandDetails) -> tau_proto::ToolOutput {
    let CommandDetails {
        status,
        signal,
        duration_seconds,
        termination_reason,
        total_lines,
        total_bytes,
        output,
        truncated,
        valid_utf8,
        saved_output,
    } = details;
    let mut result = tau_proto::ToolOutput::new()
        .body(output)
        .shell_process_facts(
            ShellProcessFacts::new(termination_reason, status, signal)
                .expect("platform wait supplies coherent process facts"),
        );
    if !valid_utf8 {
        result = result.custom_header("valid_utf8", "false");
    }
    if truncated {
        if let Some(total_lines) = total_lines {
            result = result.custom_header("total_lines", total_lines.to_string());
        }
        if let Some(total_bytes) = total_bytes {
            result = result.custom_header("total_bytes", total_bytes.to_string());
        }
        result = result.custom_header(
            "truncation_warning",
            "Fetching excessive output is inefficient; prefer narrower commands or filters.",
        );
    }
    result = result.output_retention(tau_proto::OutputRetention {
        omission: truncated.then_some(tau_proto::OutputOmission {
            // A streamed tail and native truncation markers are not an exact
            // measurement of omitted bytes from this rendering scope.
            rendered_bytes_omitted: None,
        }),
        saved: saved_output.as_ref().map(SavedArtifact::facts),
    });
    if let Some(duration_seconds) = duration_seconds {
        result = result.duration(path_std_time::Duration::from_secs(duration_seconds));
    }
    result
}
