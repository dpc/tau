//! Interactive chat as a socket client of the harness daemon: input
//! loop, draft debouncer, and the threading glue that joins them.

use std::sync::atomic as path_std_sync_atomic;
use std::{cell as path_std_cell, sync as path_std_sync};

use tau_config::settings as path_tau_config_settings;

use crate::{list_agents as path_crate_list_agents, theme as path_crate_theme};

#[cfg(test)]
mod agent_picker_tests;
mod blob_edit;
mod blob_rpc;
mod clipboard_export;
pub(crate) mod cold_attach_stager;
#[cfg(test)]
mod configuration_tests;
mod delivery_memory;
mod edit_prompt_completion;
#[cfg(test)]
mod event_message_tests;
pub(crate) mod extension_command;
mod interactive_exit;
mod paste_upload;
#[cfg(test)]
mod recorded_line_routing_tests;
mod renderer_scheduler;
pub(crate) mod replay_occurrences;
mod session_completion;
mod shell_completion;

#[cfg(test)]
mod ui_io_tests;
use std::borrow::Cow;
use std::collections::HashMap;
#[cfg(test)]
use std::io::BufReader;
use std::io::{self, BufWriter, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use cold_attach_stager::{ColdAttachStager, renderer_event_from_delivery};
use delivery_memory::{DeliveryMemoryCut, DeliveryMemoryTracker};
use edit_prompt_completion::{EditPromptCompletion, ResponseSelector, conversation_agents_dir};
use renderer_scheduler::{LocalRendererSender, RemoteRendererSender, RendererCommandScheduler};
use session_completion::SessionCompletion;
use tau_cli_term::RendererDeliveryId;
use tau_config::settings::{CliBindingAction, HarnessConfigSource};
use tau_harness::SessionLaunchStatus;
use tau_harness::ui_alert::UiAlertListener;
use tau_proto::{
    CborValue, Event, HarnessInputMessage, HarnessOutputMessage, PeerInputReader, PeerOutputWriter,
    SessionId, UiFocusChanged, UiPromptDraft, UiPromptSubmitted, UnixMicros,
};

use crate::action_commands::ActionCommandState;
use crate::agent_navigation::AgentNavigation;
use crate::daemon::{
    DaemonCliOverrides, DaemonHandle, daemon_output_for_chat_session, resolve_daemon,
    storage_mode_from_ephemeral,
};
use crate::event_renderer::selection_intent::{EmptyUiTarget, SelectionIntent, UiTarget};
use crate::event_renderer::{EventRenderer, ToolTimerNotifier, ToolTimerState, UiIoStats};
use crate::peer_exit::PeerExit;
use crate::prompt_history::{PromptHistoryAdmission, PromptHistoryStore};
use crate::shell_submission::{ShellAdmission, ShellSubmission};
use crate::tool_render::ui_dir_block;
use crate::transcript_markers::TranscriptMarkers;
use crate::ui_client::subscription_handoff::SubscriptionHandoff;
#[cfg(test)]
use crate::ui_prompt::create_user_agent_prompt;
use crate::ui_prompt::{CreateUserAgentPromptOptions, DEFAULT_AGENT_ROLE, PromptCommandHandling};
use crate::{CliError, MUTEX_POISONED, build_banner, locked, ui_logging};

#[cfg(test)]
fn agent_id(value: &str) -> tau_proto::AgentId {
    tau_proto::AgentId::parse(value).expect("test agent id")
}

/// Cumulative protocol-I/O accounting shared by UI socket writers and readers.
pub(crate) type UiIoMeter = tau_client::ProtocolIoMeter;
type UiIoCumulativeStats = tau_client::ProtocolIoCumulativeStats;

/// Allocates the next process-local identity for one renderer delivery.
fn allocate_renderer_delivery_id(
    next_delivery_id: &path_std_cell::Cell<u64>,
) -> RendererDeliveryId {
    let delivery_id = next_delivery_id.get();
    next_delivery_id.set(
        delivery_id
            .checked_add(1)
            .expect("renderer delivery identity exhausted"),
    );
    RendererDeliveryId::new(delivery_id)
}

struct UiIoTracker {
    inner: tau_client::ProtocolIoTracker,
}

impl UiIoTracker {
    fn new(meter: UiIoMeter) -> Self {
        Self {
            inner: tau_client::ProtocolIoTracker::new(meter),
        }
    }

    fn recv_timeout(&self) -> Duration {
        self.inner.recv_timeout()
    }

    fn sample_if_due(&mut self, renderer: &mut EventRenderer) -> bool {
        if let Some(stats) = self.inner.sample_if_due() {
            handle_ui_io_sample(stats, renderer);
            return true;
        }
        false
    }

    fn sample_now(&mut self, renderer: &mut EventRenderer) {
        let stats = self.inner.sample_now();
        handle_ui_io_sample(stats, renderer);
    }
}

fn handle_ui_io_sample(stats: tau_client::ProtocolIoRollingStats, renderer: &mut EventRenderer) {
    log_ui_io_sample_if_yellow(&stats.sample);
    renderer.handle_ui_io_sample(UiIoStats {
        uplink_max_bytes_per_sec: stats.uplink_max_bytes_per_sec,
        downlink_max_bytes_per_sec: stats.downlink_max_bytes_per_sec,
    });
}

fn log_ui_io_sample_if_yellow(sample: &tau_client::ProtocolIoSample) {
    let uplink_yellow = sample.uplink_bytes >= crate::event_renderer::UI_IO_MEDIUM_BYTES_PER_SEC;
    let downlink_yellow =
        sample.downlink_bytes >= crate::event_renderer::UI_IO_MEDIUM_BYTES_PER_SEC;
    if !uplink_yellow && !downlink_yellow {
        return;
    }
    let direction = match (uplink_yellow, downlink_yellow) {
        (true, true) => "both",
        (true, false) => "uplink",
        (false, true) => "downlink",
        (false, false) => "none",
    };
    tracing::info!(
        target: "tau_cli::ui_io",
        direction,
        uplink_bytes = sample.uplink_bytes,
        downlink_bytes = sample.downlink_bytes,
        uplink_breakdown = %tau_client::format_protocol_io_breakdown(&sample.uplink_breakdown),
        downlink_breakdown = %tau_client::format_protocol_io_breakdown(&sample.downlink_breakdown),
        "ui io exceeded yellow threshold"
    );
}

/// Serializes and accounts for one interactive UI connection's outbound frames.
pub(crate) struct UiWriter {
    writer: PeerOutputWriter<BufWriter<Box<dyn Write + Send>>>,
    meter: UiIoMeter,
}

impl UiWriter {
    /// Wraps an outbound stream with framed-message encoding and I/O
    /// accounting.
    pub(crate) fn new<W>(writer: W, meter: UiIoMeter) -> Self
    where
        W: Write + Send + 'static,
    {
        Self {
            writer: PeerOutputWriter::new(BufWriter::new(Box::new(writer))),
            meter,
        }
    }

    fn send_frame(
        &mut self,
        message: &HarnessInputMessage,
        diagnostic_seq: Option<u64>,
    ) -> io::Result<()> {
        let hold_started = Instant::now();
        let frame_bytes = self
            .writer
            .write_message_with_size(message)
            .map_err(io::Error::other)?;
        let flush_started = Instant::now();
        self.writer.flush()?;
        let flushed_at = Instant::now();
        let metering_started = Instant::now();
        self.meter.record_uplink_frame_bytes(message, frame_bytes);
        tracing::trace!(
            target: "tau_cli::frontend_progress",
            diagnostic_seq,
            message_kind = tau_client::harness_input_message_name(message),
            encoded_bytes = frame_bytes.get(),
            write_us = flush_started.duration_since(hold_started).as_micros(),
            flush_us = flushed_at.duration_since(flush_started).as_micros(),
            metering_us = metering_started.elapsed().as_micros(),
            total_hold_us = hold_started.elapsed().as_micros(),
            "terminal UI uplink written and flushed"
        );
        Ok(())
    }
}

/// Shared writer handle: the input loop and prompt-draft debounce thread both
/// send events on one socket. The application protocol is a stream of
/// self-delimiting CBOR items, so the mutex serializes each complete item and
/// prevents concurrent producers from interleaving its bytes. This is
/// application-level serialization, not reliance on atomic stream writes or
/// `PIPE_BUF`.
type WriterHandle = Arc<Mutex<UiWriter>>;

/// Wrapping process-local identity for content-free submission diagnostics.
static NEXT_PROMPT_SUBMISSION_DIAGNOSTIC_SEQ: AtomicU64 = AtomicU64::new(1);

const RENDERER_QUEUE_MAX_ITEMS: usize = 1_024;
const RENDERER_QUEUE_MAX_BYTES: usize = 64 * 1024 * 1024;
const CHAT_UI_CLIENT_NAME: &str = "tau-cli";
static LAST_QUEUE_STALL_WARNING: std::sync::OnceLock<Mutex<Option<Instant>>> =
    path_std_sync::OnceLock::new();

fn admit_queue_stall_warning(now: Instant) -> bool {
    let mut last = LAST_QUEUE_STALL_WARNING
        .get_or_init(|| Mutex::new(None))
        .lock()
        .expect(MUTEX_POISONED);
    if last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(5)) {
        return false;
    }
    *last = Some(now);
    true
}

/// Byte permits for the bounded socket-to-renderer queue.
struct RendererByteBudget {
    /// Encoded bytes currently admitted but not dequeued.
    used: Mutex<usize>,
    /// Wakes socket admission after the renderer releases bytes.
    available: Condvar,
}

impl RendererByteBudget {
    fn new() -> Self {
        Self {
            used: Mutex::new(0),
            available: Condvar::new(),
        }
    }

    fn acquire(&self, bytes: usize) {
        self.acquire_inner(bytes, None);
    }

    /// Acquires bytes while notifying a test after observing a full budget.
    #[cfg(test)]
    fn acquire_after_wait_observed(&self, bytes: usize, hook: &mut dyn FnMut()) {
        self.acquire_inner(bytes, Some(hook));
    }

    /// Implements byte admission with an optional one-shot full-budget hook.
    fn acquire_inner(&self, bytes: usize, mut wait_observed: Option<&mut dyn FnMut()>) {
        let mut used = self.used.lock().expect(MUTEX_POISONED);
        while RENDERER_QUEUE_MAX_BYTES.saturating_sub(*used) < bytes {
            if let Some(hook) = wait_observed.take() {
                hook();
            }
            used = self.available.wait(used).expect(MUTEX_POISONED);
        }
        *used += bytes;
    }

    fn release(&self, bytes: usize) -> usize {
        let mut used = self.used.lock().expect(MUTEX_POISONED);
        *used = used.saturating_sub(bytes);
        let remaining = *used;
        self.available.notify_all();
        remaining
    }
}

struct UiConnection {
    /// Harness-to-UI protocol stream.
    read_stream: Box<dyn Read + Send>,
    /// Shared UI-to-harness protocol writer.
    writer: WriterHandle,
    /// Transport-specific active read cancellation used before joining workers.
    shutdown: UiTransportShutdown,
}

/// Active cancellation available for a UI transport's blocking read.
enum UiTransportShutdown {
    /// Parent endpoint paired with the harness's initial standard output.
    InitialStdio(UnixStream),
    /// Clone of an attached harness socket.
    Socket(UnixStream),
}

impl UiTransportShutdown {
    /// Returns the stream used to bound the admission handshake.
    fn stream(&self) -> &UnixStream {
        match self {
            Self::InitialStdio(stream) | Self::Socket(stream) => stream,
        }
    }

    /// Interrupts any blocking transport read before worker joins.
    fn cancel(self) {
        let stream = match self {
            Self::InitialStdio(stream) | Self::Socket(stream) => stream,
        };
        let _ = stream.shutdown(Shutdown::Both);
    }
}

fn connect_ui_transport(
    daemon: &mut DaemonHandle,
    ui_io_meter: &UiIoMeter,
    startup_started_at: Instant,
) -> Result<UiConnection, CliError> {
    if let Some(initial_ui) = daemon.take_initial_ui_stdio() {
        tracing::debug!(target: "tau_cli::startup", "using harness stdio for initial UI connection");
        return Ok(UiConnection {
            read_stream: initial_ui.stdout,
            writer: Arc::new(Mutex::new(UiWriter::new(
                initial_ui.stdin,
                ui_io_meter.clone(),
            ))),
            shutdown: UiTransportShutdown::InitialStdio(initial_ui.shutdown_stream.ok_or_else(
                || {
                    CliError::Participant(
                        "owned harness initial UI transport cannot cancel reads".to_owned(),
                    )
                },
            )?),
        });
    }

    let socket_path = daemon.socket_path()?;
    tracing::debug!(target: "tau_cli::startup", socket_path = %socket_path.display(), "connecting to harness daemon socket");
    let stream = UnixStream::connect(&socket_path)?;
    tracing::debug!(target: "tau_cli::startup", elapsed_ms = startup_started_at.elapsed().as_millis(), "connected to harness daemon socket");
    let read_stream = stream.try_clone()?;
    let shutdown_stream = read_stream.try_clone()?;
    Ok(UiConnection {
        read_stream: Box::new(read_stream),
        writer: Arc::new(Mutex::new(UiWriter::new(stream, ui_io_meter.clone()))),
        shutdown: UiTransportShutdown::Socket(shutdown_stream),
    })
}

/// Lock the writer, write one frame and flush. Returns the underlying
/// `io::Error` on failure so callers can use `?` or discard with
/// `let _ = …`.
fn send_frame(writer: &WriterHandle, message: &HarnessInputMessage) -> io::Result<()> {
    send_frame_with_diagnostic(writer, message, None)
}

/// Sends one frame with optional process-local diagnostic correlation.
fn send_frame_with_diagnostic(
    writer: &WriterHandle,
    message: &HarnessInputMessage,
    diagnostic_seq: Option<u64>,
) -> io::Result<()> {
    let started = Instant::now();
    let mut writer = locked(writer);
    let acquired = Instant::now();
    let result = writer.send_frame(message, diagnostic_seq);
    let writer_total_hold_us = acquired.elapsed().as_micros();
    drop(writer);
    tracing::trace!(
        target: "tau_cli::frontend_progress",
        diagnostic_seq,
        message_kind = tau_client::harness_input_message_name(message),
        writer_wait_us = acquired.duration_since(started).as_micros(),
        writer_total_hold_us,
        writer_total_us = started.elapsed().as_micros(),
        "terminal UI writer lock lifecycle"
    );
    result
}

fn send_handshake_frame(
    writer: &WriterHandle,
    read_stream: &mut Box<dyn Read + Send>,
    message: &HarnessInputMessage,
) -> Result<(), CliError> {
    match send_frame(writer, message) {
        Ok(()) => Ok(()),
        Err(error) => Err(startup_disconnect_or_io_error(read_stream, error)),
    }
}

fn startup_disconnect_or_io_error(
    read_stream: &mut Box<dyn Read + Send>,
    error: io::Error,
) -> CliError {
    let mut reader = PeerInputReader::new(read_stream);
    match reader.read_message() {
        Ok(Some(HarnessOutputMessage::Disconnect(disconnect))) => CliError::DaemonExited(
            disconnect
                .reason
                .unwrap_or_else(|| "harness disconnected during startup handshake".to_owned()),
        ),
        _ => CliError::Io(error),
    }
}

/// Convenience wrapper around [`send_frame`] for [`Event`] payloads.
pub(crate) fn send_event(writer: &WriterHandle, event: &Event) -> io::Result<()> {
    send_frame(writer, &durable_emit_message(event))
}

/// Sends the production cancellation event through the direct uplink.
fn send_cancel_prompt_frame(
    writer: &WriterHandle,
    session_id: &tau_proto::SessionId,
    target_agent_id: Option<tau_proto::AgentId>,
) -> io::Result<()> {
    send_event(
        writer,
        &crate::ui_events::cancel_prompt(session_id, target_agent_id),
    )
}

/// Send the point-to-point lifecycle request used by `:quit-session`.
fn send_ui_shutdown_request(writer: &WriterHandle) -> io::Result<()> {
    send_frame(
        writer,
        &HarnessInputMessage::UiShutdownRequest(tau_proto::UiShutdownRequest {}),
    )
}

/// Wrap an event in the interactive UI's durable-by-default Emit message.
fn durable_emit_message(event: &Event) -> HarnessInputMessage {
    HarnessInputMessage::emit(event.clone())
}

/// Moves a one-shot event into the interactive UI's durable Emit message.
fn durable_emit_message_owned(event: Event) -> HarnessInputMessage {
    HarnessInputMessage::emit(event)
}

fn format_ui_io_cumulative_stats(stats: &UiIoCumulativeStats) -> String {
    tau_client::format_protocol_io_cumulative_stats(
        "UI event I/O cumulative stats",
        "uplink",
        "downlink",
        "no UI frames recorded yet",
        stats,
    )
}

fn format_ui_io_stats(meter: &UiIoMeter) -> String {
    let cumulative = format_ui_io_cumulative_stats(&meter.cumulative_stats());
    let diagnostics = meter.format_diagnostics();
    if diagnostics.is_empty() {
        cumulative
    } else {
        format!("{cumulative}\n\n{diagnostics}")
    }
}

fn handle_debug_command_text(
    text: &str,
    meter: &UiIoMeter,
    writer: &WriterHandle,
    mut command_feedback: impl FnMut(&str),
) -> bool {
    use crate::debug_commands::DebugCommand;

    match crate::debug_commands::parse(text) {
        Ok(Some(DebugCommand::UiEventStats)) => command_feedback(&format_ui_io_stats(meter)),
        Ok(Some(DebugCommand::ExtensionEventStats(name))) => {
            let _ = send_frame(writer, &extension_command::stats_request(Some(name)));
        }
        Ok(None) => return false,
        Err(usage) => command_feedback(usage),
    }
    true
}

fn handle_extension_command_text(
    text: &str,
    writer: &WriterHandle,
    version: Option<tau_proto::ProtocolVersion>,
    mut show_usage: impl FnMut(&str),
) -> bool {
    match extension_command::parse(text) {
        Ok(Some(message)) => {
            if let Some(error) = extension_command::support_error(&message, version) {
                show_usage(error);
            } else {
                let _ = send_frame(writer, &message);
            }
            true
        }
        Ok(None) => false,
        Err(usage) => {
            show_usage(usage);
            true
        }
    }
}

fn current_role_name(
    current_role_state: &Arc<Mutex<Option<String>>>,
    print_local: &impl Fn(&str),
) -> Option<String> {
    match current_role_state.lock().ok().and_then(|role| role.clone()) {
        Some(role) => Some(role),
        None => {
            print_local("no selected role yet");
            None
        }
    }
}

fn send_current_role_update(
    writer: &WriterHandle,
    current_role_state: &Arc<Mutex<Option<String>>>,
    action: tau_proto::UiRoleUpdateAction,
    print_local: &impl Fn(&str),
) {
    let Some(role) = current_role_name(current_role_state, print_local) else {
        return;
    };
    let _ = send_event(
        writer,
        &Event::UiRoleUpdate(tau_proto::UiRoleUpdate { role, action }),
    );
}

fn cycle_role_in_groups(
    writer: &WriterHandle,
    current_role_state: &Arc<Mutex<Option<String>>>,
    role_group_memory: &Arc<Mutex<HashMap<String, String>>>,
    groups: &[tau_proto::HarnessRoleGroup],
    alternate: bool,
    print_local: &impl Fn(&str),
) -> Option<String> {
    if groups.is_empty() {
        print_local("cycle-role: no agent roles are available yet");
        return None;
    }
    let current = current_role_state.lock().ok().and_then(|role| role.clone());
    let mut memory = role_group_memory
        .lock()
        .map(|memory| memory.clone())
        .unwrap_or_default();
    remember_group_role(&mut memory, groups, current.as_deref());
    let Some(next) = next_role_in_groups(current.as_deref(), groups, alternate, &memory) else {
        print_local("cycle-role: no agent roles are available yet");
        return None;
    };
    remember_group_role(&mut memory, groups, Some(&next));
    if let Ok(mut shared_memory) = role_group_memory.lock() {
        *shared_memory = memory;
    }
    let selected = next.clone();
    let _ = send_event(
        writer,
        &Event::UiRoleSelect(tau_proto::UiRoleSelect { role: next }),
    );
    Some(selected)
}

fn remember_group_role(
    memory: &mut HashMap<String, String>,
    groups: &[tau_proto::HarnessRoleGroup],
    role: Option<&str>,
) {
    let Some(role) = role else {
        return;
    };
    if let Some(group) = groups
        .iter()
        .find(|group| group.roles.iter().any(|candidate| candidate == role))
    {
        memory.insert(group.name.clone(), role.to_owned());
    }
}

fn next_role_in_groups(
    current: Option<&str>,
    groups: &[tau_proto::HarnessRoleGroup],
    alternate: bool,
    memory: &HashMap<String, String>,
) -> Option<String> {
    let current_pos = current.and_then(|current| {
        groups.iter().enumerate().find_map(|(group_index, group)| {
            group
                .roles
                .iter()
                .position(|role| role == current)
                .map(|role_index| (group_index, role_index))
        })
    });
    if alternate {
        let (group_index, role_index) = current_pos.unwrap_or((0, 0));
        let roles = groups.get(group_index)?.roles.as_slice();
        return roles.get((role_index + 1) % roles.len()).cloned();
    }
    let next_group = current_pos.map_or(0, |(group_index, _)| (group_index + 1) % groups.len());
    let group = groups.get(next_group)?;
    memory
        .get(&group.name)
        .filter(|role| group.roles.iter().any(|candidate| candidate == *role))
        .cloned()
        .or_else(|| group.roles.first().cloned())
}

fn cycle_role(
    writer: &WriterHandle,
    current_role_state: &Arc<Mutex<Option<String>>>,
    roles_available: &Arc<Mutex<Vec<String>>>,
    print_local: &impl Fn(&str),
) -> Option<String> {
    let roles = match roles_available.lock() {
        Ok(roles) => roles.clone(),
        Err(_) => Vec::new(),
    };
    if roles.is_empty() {
        print_local("cycle-role: no agent roles are available yet");
        return None;
    }
    let current = current_role_state.lock().ok().and_then(|role| role.clone());
    let next = match current
        .as_deref()
        .and_then(|current| roles.iter().position(|role| role == current))
    {
        Some(index) => roles[(index + 1) % roles.len()].clone(),
        None => roles[0].clone(),
    };
    let selected = next.clone();
    let _ = send_event(
        writer,
        &Event::UiRoleSelect(tau_proto::UiRoleSelect { role: next }),
    );
    Some(selected)
}

/// Debounce period for `UiPromptDraft` emission while the user is
/// typing. Kept generous on purpose: the only consumer today
/// (std-notifications) only cares about second-or-better resolution
/// to bump its idle deadline.
const DRAFT_DEBOUNCE: Duration = Duration::from_secs(1);
const EOF_DURING_AGENT_NOTICE: &str =
    "An agent is still running; use :quit-session to terminate the session in progress.";
const TREE_NAVIGATION_USAGE: &str = ":tree: use a prompt anchor, `root`, or explicit `node <id>`";

pub(crate) fn supports_agent_effort(
    harness_protocol_version: Option<tau_proto::ProtocolVersion>,
) -> bool {
    harness_protocol_version >= Some(tau_proto::ProtocolVersion::new(7, 2))
}

pub(crate) fn agent_effort_support_error(
    harness_protocol_version: Option<tau_proto::ProtocolVersion>,
) -> Option<&'static str> {
    (!supports_agent_effort(harness_protocol_version))
        .then_some(":effort requires a harness with protocol 7.2 or newer")
}

pub(crate) const PROMPT_IMPORT_TEMPLATE: &str = ":prompt import template";
const PROMPT_RESPOND: &str = ":prompt respond";
const PROMPT_RESPOND_HISTORY: &str = ":prompt respond-history";
const PROMPT_EXPORT_CLIPBOARD: &str = ":prompt export clipboard";
const BLOB_EXPORT_CLIPBOARD: &str = ":blob export clipboard";
const BLOB_EDIT: &str = ":blob edit";
const PROVIDER_COMMAND: &str = ":provider";
const PROVIDER_USAGE: &str = ":provider usage";

const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    (
        BLOB_EXPORT_CLIPBOARD,
        "Copy a blob as text, native image, or file automatically; override with --raw, --mime TYPE, or --file [--name BASENAME]",
    ),
    (
        BLOB_EDIT,
        "Edit a local blob copy in your editor; publish a new blob only when changed",
    ),
    (":quit", "Quit this UI using the current session policy"),
    (":q", "Alias for :quit"),
    (
        ":quit-force",
        "Force this UI to quit; queued terminal input may leak to the shell",
    ),
    (":quit-session", "Quit the session and every attached UI"),
    (":cancel", "Cancel the current in-flight prompt"),
    (
        ":retry",
        "Run the selected agent's delayed provider retry now",
    ),
    (
        ":extension restart",
        "Restart a named extension (interrupts calls) or retry all exhausted extensions",
    ),
    (
        ":extension stats",
        "Show extension I/O totals or inspect one configured name",
    ),
    (":detach", "Disconnect this UI and keep the session running"),
    (
        crate::binding_commands::ROOT,
        "Run a terminal binding action; type a space to list actions",
    ),
    (
        ":model",
        "Switch selected agent model (e.g. :model openai/gpt-5)",
    ),
    (":agent", "Manage agent transcript navigation"),
    (
        ":new",
        "Start a new agent, optionally with a role (`:new reviewer`)",
    ),
    (":name", "Alias for :agent name on the selected agent"),
    (
        ":ephemeral",
        "Stage the next :new agent as memory-only (:ephemeral on|off)",
    ),
    (":suspend", "Alias for :agent suspend on the selected agent"),
    (":resume", "Alias for :agent resume on the selected agent"),
    (":role", "Switch, create, edit, or delete an agent role"),
    (
        PROMPT_IMPORT_TEMPLATE,
        "Replace the editor with a configured custom prompt template",
    ),
    (
        PROMPT_RESPOND,
        "Edit with a prior response; type a space for previews (response_rel_idx or agent_id/seq)",
    ),
    (
        PROMPT_RESPOND_HISTORY,
        "Edit the prompt with the complete durable Markdown conversation",
    ),
    (
        PROMPT_EXPORT_CLIPBOARD,
        "Copy the response editor's text; type a space for previews (response_rel_idx or agent_id/seq)",
    ),
    (
        ":skill",
        "Invoke a user-invocable skill (e.g. :skill jujutsu optional args)",
    ),
    (
        ":session-stats",
        "Print flat token totals for the current session",
    ),
    (
        ":tree",
        "Print prompt rewind anchors (`:tree <anchor>` rewinds before that prompt)",
    ),
    (
        ":compact",
        "Force a provider-side compaction pass on the current session",
    ),
    (":fast", "Toggle Fast mode"),
    (
        ":set",
        "Set a UI setting (e.g. :set show-diff true); Tab cycles names + values",
    ),
    (
        ":theme",
        "Switch this UI's theme for this run; Tab cycles available themes",
    ),
    (":version", "Print Tau version and build information"),
    (
        PROVIDER_USAGE,
        "Show observed quota remaining and reset times for all reporting providers",
    ),
    (
        ":provider-auth",
        "Add or replace a provider profile (runs `tau provider add [kind]`)",
    ),
    (
        crate::debug_commands::ROOT,
        "Inspect protocol I/O counters; type a space to list reports",
    ),
];

pub(crate) const EFFORT_COMMAND: (&str, &str) = (
    ":effort",
    "Set selected or next new agent effort (`:effort <value|reset>`)",
);

/// Reserve local command names, including namespaces with only subcommand menu
/// entries.
pub(crate) fn builtin_action_state() -> ActionCommandState {
    ActionCommandState::new(BUILTIN_COMMANDS.iter().map(|(name, _)| *name).chain([
        ":extension",
        EFFORT_COMMAND.0,
        PROVIDER_COMMAND,
    ]))
}

/// Single-slot mailbox the input loop pushes the latest prompt
/// snapshot into; the debounce thread drains it. `pending = None` +
/// `done = false` means "nothing to send, keep waiting"; `done =
/// true` is the shutdown signal.
#[derive(Default)]
pub(crate) struct DraftSlot {
    /// Latest snapshot paired with the draft epoch captured at enqueue time.
    ///
    /// A target change or submission advances [`Self::epoch`] and clears this
    /// slot, so the debounce worker rejects a snapshot from the former draft.
    pub(crate) pending: Option<(u64, UiPromptDraft)>,
    /// Whether prompt-draft snapshots include the current prompt buffer.
    pub(crate) send_content: bool,
    /// Generation incremented whenever pending draft data becomes stale.
    pub(crate) epoch: u64,
    /// Shutdown request that wakes and terminates the debounce worker.
    pub(crate) done: bool,
}

/// Shared handle for the debounce mailbox. Wakeups are coordinated
/// via the `Condvar`; the debounce thread waits on it for new drafts
/// or a shutdown signal, the input loop notifies it on every
/// `BufferChanged`.
type DraftHandle = Arc<(Mutex<DraftSlot>, Condvar)>;

/// Send the first queued draft immediately, then coalesce later edits into the
/// latest snapshot sent at most once per `DRAFT_DEBOUNCE`. The sleep is
/// interruptible via the `done` shutdown signal so process exit is prompt.
///
/// Never drops a notification: a draft pushed during the
/// sleep stays in the slot and is sent on the next iteration.
fn debounce_loop(handle: DraftHandle, writer: WriterHandle) {
    debounce_loop_with_period(handle, writer, DRAFT_DEBOUNCE);
}

/// Runs the prompt-draft coalescer with its caller-selected period.
fn debounce_loop_with_period(handle: DraftHandle, writer: WriterHandle, period: Duration) {
    debounce_loop_with_wait(handle, writer, |handle| {
        let (mtx, cv) = handle.as_ref();
        let g = locked(mtx);
        let (g, _timed_out) = cv
            .wait_timeout_while(g, period, |s| !s.done)
            .expect(MUTEX_POISONED);
        !(g.done && g.pending.is_none())
    });
}

/// Runs the prompt-draft coalescer and delegates the post-send boundary wait.
///
/// Production waits one debounce period; tests use an explicit boundary to
/// verify ordering without treating wall-clock scheduling as behavior.
pub(crate) fn debounce_loop_with_wait(
    handle: DraftHandle,
    writer: WriterHandle,
    mut wait_after_send: impl FnMut(&DraftHandle) -> bool,
) {
    let (mtx, cv) = &*handle;
    loop {
        // Wait for a draft to send, or shutdown.
        let snapshot = {
            let mut g = locked(mtx);
            while g.pending.is_none() && !g.done {
                g = cv.wait(g).expect(MUTEX_POISONED);
            }
            if g.done && g.pending.is_none() {
                return;
            }
            g.pending.take()
        };
        if let Some((epoch, draft)) = snapshot {
            // Best-effort: a write failure means the socket is gone,
            // and the input loop will notice on its next write.
            let _ = send_draft_snapshot_with_before_writer(
                &writer,
                handle.as_ref(),
                epoch,
                draft,
                || {},
            );
        }
        if !wait_after_send(&handle) {
            return;
        }
    }
}

/// Sends an eligible draft after revalidating it inside the serialized writer
/// boundary.
///
/// `before_writer` exposes the validation-to-writer boundary to deterministic
/// concurrency tests. Lock ordering is always writer then draft slot here.
/// Invalidation only holds the draft slot and releases it before prompt
/// submission acquires the writer, so this nesting cannot form a lock cycle.
pub(crate) fn send_draft_snapshot_with_before_writer(
    writer: &WriterHandle,
    handle: &(Mutex<DraftSlot>, Condvar),
    epoch: u64,
    draft: UiPromptDraft,
    before_writer: impl FnOnce(),
) -> io::Result<bool> {
    if !should_send_draft_snapshot(handle, epoch) {
        return Ok(false);
    }
    before_writer();
    let mut writer = locked(writer);
    if !should_send_draft_snapshot(handle, epoch) {
        return Ok(false);
    }
    writer.send_frame(&durable_emit_message(&Event::UiPromptDraft(draft)), None)?;
    Ok(true)
}

pub(crate) fn should_send_draft_snapshot(handle: &(Mutex<DraftSlot>, Condvar), epoch: u64) -> bool {
    let (mtx, _cv) = handle;
    let g = locked(mtx);
    !g.done && g.epoch == epoch
}

pub(crate) fn invalidate_pending_draft(handle: &(Mutex<DraftSlot>, Condvar)) {
    let (mtx, cv) = handle;
    if let Ok(mut g) = mtx.lock() {
        g.epoch = g.epoch.wrapping_add(1);
        g.pending = None;
        cv.notify_one();
    }
}

/// Queue a debounced prompt-draft snapshot with the currently viewed agent
/// target captured by the caller.
pub(crate) fn queue_prompt_draft_snapshot(
    handle: &(Mutex<DraftSlot>, Condvar),
    session_id: SessionId,
    target_agent_id: Option<tau_proto::AgentId>,
    (text, protected): (String, bool),
) {
    let (mtx, cv) = handle;
    if let Ok(mut g) = mtx.lock() {
        let text = if g.send_content {
            redact_sensitive_draft(&text).or_else(|| (!protected).then_some(text))
        } else {
            None
        };
        g.pending = Some((
            g.epoch,
            UiPromptDraft {
                session_id,
                target_agent_id,
                text,
            },
        ));
        cv.notify_one();
    }
}

/// Start a new draft epoch and queue the current buffer under a new viewed
/// agent target.
pub(crate) fn retarget_prompt_draft_snapshot(
    handle: &(Mutex<DraftSlot>, Condvar),
    session_id: SessionId,
    target_agent_id: Option<tau_proto::AgentId>,
    draft: (String, bool),
) {
    invalidate_pending_draft(handle);
    queue_prompt_draft_snapshot(handle, session_id, target_agent_id, draft);
}

/// Bindings that preserve pending creates and rejected draft recovery.
pub(crate) const DISPLAY_ONLY_ACTIONS: &[&str] = &["verbose-mode-toggle"];

/// Encode configured prompt bindings for the terminal.
pub(crate) fn prompt_bindings(
    settings: &path_tau_config_settings::CliSettings,
) -> impl Iterator<Item = (String, String)> {
    settings
        .bind
        .iter()
        .map(|(key, action)| (key.clone(), encode_binding_action(action)))
}

fn encode_binding_action(action: &CliBindingAction) -> String {
    let Some(command) = action.command.as_deref().filter(|c| !c.is_empty()) else {
        return action.action.clone();
    };
    format!(
        "{}:{}:{}",
        action.action,
        if action.trim { "trim" } else { "raw" },
        command,
    )
}

/// Enqueues one decoded delivery while preserving its decode correlation and
/// original decoded event box.
fn enqueue_remote_delivery(
    delivery: cold_attach_stager::RendererDelivery,
    delivery_memory: Option<&DeliveryMemoryTracker>,
    remote_tx: &RemoteRendererSender,
    renderer_byte_budget: &RendererByteBudget,
    queued_remote_items: &path_std_sync_atomic::AtomicUsize,
    renderer_arbiter: &Mutex<()>,
    remote_admitted: &path_std_sync_atomic::AtomicU64,
) -> bool {
    let delivery_id = delivery.delivery_id;
    let queue_bytes = delivery.queue_bytes;
    let presentation = delivery.presentation;
    let abandoned_shell_starts = delivery.abandoned_shell_starts;
    let cmd = RendererCmd::Remote {
        event: delivery.event,
        publisher: delivery.publisher,
        replay: delivery.replay,
        presentation,
        abandoned_shell_starts,
        recorded_at: delivery.recorded_at,
        delivery_id,
        queue_bytes,
        enqueued_at: Instant::now(),
        folded_frames: Vec::new(),
    };
    let enqueue_started = Instant::now();
    tracing::trace!(
        target: "tau_cli::frontend_progress",
        delivery_id = delivery_id.get(),
        frame_bytes = queue_bytes,
        "renderer event admission started"
    );
    renderer_byte_budget.acquire(queue_bytes);
    let queued_items = queued_remote_items.fetch_add(1, Ordering::AcqRel) + 1;
    {
        let _guard = renderer_arbiter.lock().expect(MUTEX_POISONED);
        remote_admitted.fetch_add(1, Ordering::AcqRel);
    }
    if remote_tx.send(cmd).is_err() {
        renderer_byte_budget.release(queue_bytes);
        queued_remote_items.fetch_sub(1, Ordering::AcqRel);
        if let Some(delivery_memory) = delivery_memory {
            delivery_memory.release(delivery_id);
        }
        return false;
    }
    if let Some(delivery_memory) = delivery_memory {
        delivery_memory.transition(delivery_id, DeliveryMemoryCut::RendererFifo);
    }
    tracing::trace!(
        target: "tau_cli::frontend_progress",
        delivery_id = delivery_id.get(),
        enqueue_wait_us = enqueue_started.elapsed().as_micros(),
        queue_items = queued_items,
        queue_bytes = *renderer_byte_budget.used.lock().expect(MUTEX_POISONED),
        "renderer event enqueued"
    );
    true
}

/// Updates intrinsic quit-command help from the harness's current decision.
fn update_ui_quit_completion_descriptions(
    completion_data: &tau_cli_term::CompletionData,
    disposition: tau_proto::UiQuitDisposition,
) {
    let description = match disposition {
        tau_proto::UiQuitDisposition::Detached => "Quit UI and leave the session running",
        tau_proto::UiQuitDisposition::Terminating => "Quit UI and shut down the session",
    };
    completion_data.set_static_command_descriptions([
        (
            tau_cli_term::CommandName::new(":quit"),
            description.to_owned(),
        ),
        (tau_cli_term::CommandName::new(":q"), description.to_owned()),
    ]);
}

/// One-shot renderer acknowledgement for the initial authoritative quit state.
type InitialQuitProjectionSender = mpsc::SyncSender<Result<(), String>>;

/// Socket-reader ownership of the initial projection until renderer enqueue.
type InitialQuitProjection = Arc<Mutex<Option<InitialQuitProjectionSender>>>;

/// Waits until the first harness-owned quit projection has updated completion
/// state, so command input never starts from a policy-only fallback.
fn await_initial_quit_disposition(
    applied: &mpsc::Receiver<Result<(), String>>,
    timeout: Duration,
) -> Result<(), CliError> {
    match applied.recv_timeout(timeout) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(CliError::Participant(format!(
            "harness quit disposition was unavailable: {error}"
        ))),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(CliError::Participant(
            "timed out waiting for harness quit disposition".to_owned(),
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(CliError::Participant(
            "harness quit disposition channel closed".to_owned(),
        )),
    }
}

/// Enqueues a quit presentation update behind earlier remote work.
fn enqueue_remote_quit_disposition(
    disposition: tau_proto::UiQuitDisposition,
    initial_applied: Option<InitialQuitProjectionSender>,
    remote_tx: &RemoteRendererSender,
    renderer_arbiter: &Mutex<()>,
    remote_admitted: &path_std_sync_atomic::AtomicU64,
) -> Result<(), Option<InitialQuitProjectionSender>> {
    {
        let _guard = renderer_arbiter.lock().expect(MUTEX_POISONED);
        remote_admitted.fetch_add(1, Ordering::AcqRel);
    }
    let cmd = RendererCmd::UiQuitDispositionChanged {
        disposition,
        initial_applied,
    };
    match remote_tx.send(cmd).map_err(|error| *error) {
        Ok(()) => Ok(()),
        Err(mpsc::SendError(RendererCmd::UiQuitDispositionChanged {
            initial_applied, ..
        })) => Err(initial_applied),
        Err(_) => unreachable!("quit projection enqueue must retain its command"),
    }
}

/// Completes the one-time initial projection barrier unless a queued renderer
/// command already owns its acknowledgement.
fn complete_initial_quit_projection(sender: &InitialQuitProjection, result: Result<(), String>) {
    if let Some(sender) = sender.lock().expect(MUTEX_POISONED).take() {
        let _ = sender.send(result);
    }
}

/// Releases and diagnoses every original frame represented by one projection.
fn release_remote_queue_frames(
    first: RendererQueueFrame,
    folded: Vec<RendererQueueFrame>,
    queued_remote_items: &path_std_sync_atomic::AtomicUsize,
    renderer_byte_budget: &RendererByteBudget,
    mut observe_delivery: impl FnMut(RendererDeliveryId),
) {
    for frame in std::iter::once(first).chain(folded) {
        let queue_items = queued_remote_items.fetch_sub(1, Ordering::AcqRel) - 1;
        let remaining_bytes = renderer_byte_budget.release(frame.queue_bytes);
        let queue_age = frame.enqueued_at.elapsed();
        tracing::trace!(
            target: "tau_cli::frontend_progress",
            delivery_id = frame.delivery_id.get(),
            queue_age_ms = queue_age.as_millis(),
            queue_items,
            queue_bytes = remaining_bytes,
            "renderer event dequeued"
        );
        observe_delivery(frame.delivery_id);
        if Duration::from_millis(500) <= queue_age && admit_queue_stall_warning(Instant::now()) {
            tracing::warn!(
                target: "tau_cli::frontend_progress",
                delivery_id = frame.delivery_id.get(),
                queue_age_ms = queue_age.as_millis(),
                queue_items,
                queue_bytes = remaining_bytes,
                "renderer queue stalled"
            );
        }
    }
}

/// Moves one folded command into handler ownership and returns its subsidiary
/// source receipts.
fn begin_remote_memory_handler(
    delivery_memory: Option<&DeliveryMemoryTracker>,
    delivery_id: RendererDeliveryId,
    folded_frames: &[RendererQueueFrame],
) -> Vec<RendererDeliveryId> {
    let folded_ids = folded_frames
        .iter()
        .map(|frame| frame.delivery_id)
        .collect::<Vec<_>>();
    if let Some(memory) = delivery_memory {
        memory.transition(delivery_id, DeliveryMemoryCut::Handler);
        for folded_id in &folded_ids {
            memory.transition(*folded_id, DeliveryMemoryCut::Handler);
        }
    }
    folded_ids
}

/// Releases every source receipt after the folded handler returns.
fn finish_remote_memory_handler(
    delivery_memory: Option<&DeliveryMemoryTracker>,
    delivery_id: RendererDeliveryId,
    folded_ids: Vec<RendererDeliveryId>,
) {
    if let Some(memory) = delivery_memory {
        memory.release(delivery_id);
        for folded_id in folded_ids {
            memory.release(folded_id);
        }
    }
}

/// Releases cold-stage receipts no longer retained or forwarded by a fold.
fn release_filtered_cold_memory(
    delivery_memory: Option<&DeliveryMemoryTracker>,
    retained_before: Vec<RendererDeliveryId>,
    forwarded: &[cold_attach_stager::RendererDelivery],
) {
    let Some(memory) = delivery_memory else {
        return;
    };
    for released in retained_before {
        if forwarded
            .iter()
            .all(|delivery| delivery.delivery_id != released)
        {
            memory.release(released);
        }
    }
}

/// Runs cold admission plus every enabled ownership reconciliation decision.
fn admit_cold_delivery(
    stager: &mut ColdAttachStager,
    delivery: cold_attach_stager::RendererDelivery,
    delivery_memory: Option<&DeliveryMemoryTracker>,
) -> Vec<cold_attach_stager::RendererDelivery> {
    let delivery_id = delivery.delivery_id;
    let retained_before = delivery_memory.map(|_| stager.retained_delivery_ids());
    let deliveries = stager.admit(delivery);
    if let Some(retained_before) = retained_before {
        let retained_after = stager.retained_delivery_ids();
        let released = retained_before
            .into_iter()
            .filter(|id| !retained_after.contains(id))
            .collect();
        release_filtered_cold_memory(delivery_memory, released, &deliveries);
        if deliveries
            .iter()
            .all(|ready| ready.delivery_id != delivery_id)
        {
            if stager.retains_delivery(delivery_id) {
                if let Some(memory) = delivery_memory {
                    memory.transition(delivery_id, DeliveryMemoryCut::ColdStaging);
                }
            } else if let Some(memory) = delivery_memory {
                memory.release(delivery_id);
            }
        }
    }
    deliveries
}

/// Moves a disconnect receipt into handler ownership.
fn begin_disconnect_memory(
    delivery_memory: Option<&DeliveryMemoryTracker>,
    delivery_id: RendererDeliveryId,
) {
    if let Some(memory) = delivery_memory {
        memory.transition(delivery_id, DeliveryMemoryCut::Handler);
    }
}

/// Releases a disconnect receipt after the handler returns.
fn finish_disconnect_memory(
    delivery_memory: Option<&DeliveryMemoryTracker>,
    delivery_id: RendererDeliveryId,
) {
    if let Some(memory) = delivery_memory {
        memory.release(delivery_id);
    }
}

pub(crate) fn run_chat(
    session_id: &tau_proto::SessionId,
    attach: bool,
    session_status: SessionLaunchStatus,
    startup_role: Option<&str>,
    cli_overrides: DaemonCliOverrides<'_>,
    ephemeral: bool,
) -> Result<(), CliError> {
    let (startup_profile, ui_logging, mut daemon, startup_started_at) = start_chat_daemon(
        session_id,
        attach,
        session_status,
        startup_role,
        cli_overrides,
        ephemeral,
    )?;
    let ui_io_meter = UiIoMeter::with_diagnostics();
    let UiConnection {
        mut read_stream,
        writer,
        shutdown,
    } = connect_ui_transport(&mut daemon, &ui_io_meter, startup_started_at)?;

    // UI connection handshake.
    send_handshake_frame(
        &writer,
        &mut read_stream,
        &crate::ui_client::hello_message(
            tau_proto::ExtensionName::parse(CHAT_UI_CLIENT_NAME)
                .expect("terminal UI name must satisfy the extension identifier grammar"),
            Some(session_id),
        ),
    )?;
    let admission = await_ui_session_admission(
        read_stream,
        session_id.clone(),
        Some(shutdown.stream()),
        UI_SESSION_ADMISSION_TIMEOUT,
    )?;
    let socket_reader_input = admission.reader;
    let harness_socket_path = daemon.socket_path()?;
    tracing::debug!(target: "tau_cli::startup", elapsed_ms = startup_started_at.elapsed().as_millis(), "verified UI session admission");
    send_frame(&writer, &HarnessInputMessage::UiEnsureMainAgent)?;
    send_frame(&writer, &crate::ui_client::chat_subscribe_message())?;
    tracing::debug!(target: "tau_cli::startup", elapsed_ms = startup_started_at.elapsed().as_millis(), "sent subscribe");

    run_chat_session(
        session_id,
        attach,
        session_status,
        startup_profile,
        ui_logging,
        daemon,
        harness_socket_path,
        ui_io_meter,
        writer,
        shutdown,
        socket_reader_input,
        admission.harness_protocol_version,
        startup_role.is_some(),
    )
}

/// Runs the interactive UI after the daemon handshake admitted this session.
#[allow(clippy::too_many_arguments)]
fn run_chat_session(
    session_id: &tau_proto::SessionId,
    attach: bool,
    session_status: SessionLaunchStatus,
    startup_profile: Option<tau_config::settings::ProfileSelection>,
    ui_logging: ui_logging::UiLogging,
    daemon: DaemonHandle,
    harness_socket_path: std::path::PathBuf,
    ui_io_meter: UiIoMeter,
    writer: WriterHandle,
    shutdown: UiTransportShutdown,
    socket_reader_input: crate::ui_client::UiInputReader,
    harness_protocol_version: Option<tau_proto::ProtocolVersion>,
    explicit_startup_role: bool,
) -> Result<(), CliError> {
    use tau_cli_term::{CommandCompletion, HighTerm};

    // The socket reader feeds a bounded remote FIFO. Local renderer commands
    // use a separate channel, while direct input/cancel uplink bypasses both.
    // Each local command captures a finite remote admission watermark. The
    // renderer drains that prefix before the local command, then services later
    // remote arrivals; socket disconnect stays at the FIFO tail.
    let remote_admitted = Arc::new(path_std_sync_atomic::AtomicU64::new(0));
    let renderer_arbiter = Arc::new(Mutex::new(()));
    let (renderer_wake_tx, renderer_wake_rx) = tau_blocking_notify_channel::channel();
    let (event_tx, event_rx) = LocalRendererSender::channel(
        remote_admitted.clone(),
        renderer_arbiter.clone(),
        renderer_wake_tx.clone(),
    );
    let (remote_tx, remote_rx) =
        RemoteRendererSender::channel(RENDERER_QUEUE_MAX_ITEMS, renderer_wake_tx);
    let renderer_byte_budget = Arc::new(RendererByteBudget::new());
    let socket_renderer_byte_budget = renderer_byte_budget.clone();
    let queued_remote_items = Arc::new(path_std_sync_atomic::AtomicUsize::new(0));
    let socket_queued_remote_items = queued_remote_items.clone();
    let socket_remote_admitted = remote_admitted.clone();
    let socket_renderer_arbiter = renderer_arbiter.clone();
    let input_shutdown_handle: Arc<Mutex<Option<tau_cli_term::TermHandle>>> =
        Arc::new(Mutex::new(None));
    let socket_input_shutdown = input_shutdown_handle.clone();
    let completion_data = tau_cli_term::CompletionData::new();
    crate::binding_commands::register_completion(&completion_data);
    crate::debug_commands::register_completion(&completion_data);
    let shell_client = Arc::new(Mutex::new(tau_shell_interaction::Client::new(
        session_id.clone(),
    )));
    let shell_admission = Arc::new(ShellAdmission::default());
    let shell_completion =
        shell_completion::ShellCompletion::new(shell_client.clone(), writer.clone());
    let (initial_quit_applied_tx, initial_quit_applied_rx) = mpsc::sync_channel(1);
    let socket_initial_quit_applied = Arc::new(Mutex::new(Some(initial_quit_applied_tx)));
    let remote_disconnected = Arc::new(AtomicBool::new(false));
    let socket_remote_disconnected = remote_disconnected.clone();
    // A new state belongs to this exact transport only; reconnects cannot reuse
    // a previous reader's successful boundary.
    let subscription_handoff = Arc::new(Mutex::new(SubscriptionHandoff::new(Some(
        session_id.clone(),
    ))));
    let peer_exit = match &shutdown {
        UiTransportShutdown::Socket(stream) => PeerExit::from_socket(stream).ok(),
        UiTransportShutdown::InitialStdio(_) => None,
    };
    let (quit_result_tx, quit_result_rx) = mpsc::channel();
    let quit_result_rx = Arc::new(Mutex::new(quit_result_rx));
    let socket_ui_io_meter = ui_io_meter.clone();
    let local_disconnect_started = Arc::new(AtomicBool::new(false));
    let socket_local_disconnect_started = local_disconnect_started.clone();
    let delivery_memory =
        tracing::enabled!(target: "tau_cli::delivery_memory", tracing::Level::TRACE)
            .then(|| Arc::new(DeliveryMemoryTracker::new()));
    let socket_delivery_memory = delivery_memory.clone();
    // Fail fast on malformed UI configuration before starting workers that
    // consume it. Silently falling back would hide broken bindings or colors.
    let dirs = path_tau_config_settings::TauDirs::default();
    let (settings, theme) = load_terminal_configuration(&dirs)?;
    let (paste_upload, paste_worker) = paste_upload::PasteUpload::spawn(writer.clone());
    let (clipboard_export, clipboard_worker) = clipboard_export::ClipboardExport::spawn(
        writer.clone(),
        session_id.clone(),
        settings.clipboard_export_max_bytes,
    );
    let blob_edit = blob_edit::BlobEdit::new(writer.clone(), session_id.clone());
    let socket_reader = spawn_socket_reader(
        socket_reader_input,
        attach,
        remote_tx,
        socket_renderer_byte_budget,
        socket_queued_remote_items,
        socket_remote_admitted,
        socket_renderer_arbiter,
        socket_input_shutdown,
        socket_initial_quit_applied,
        socket_remote_disconnected,
        subscription_handoff.clone(),
        socket_ui_io_meter,
        socket_local_disconnect_started,
        socket_delivery_memory,
        quit_result_tx,
        paste_upload.clone(),
        clipboard_export.clone(),
        blob_edit.clone(),
    );

    // Terminal setup.
    let commands: Vec<CommandCompletion> = BUILTIN_COMMANDS
        .iter()
        .map(|(name, description)| CommandCompletion::new(*name, *description))
        .collect();
    let action_state = builtin_action_state();
    let markers = Arc::new(TranscriptMarkers::from_settings(&settings));
    let prompt = crate::theme::active_prompt_marker(&theme, &markers.prompt, None);
    let project_root = match &daemon {
        DaemonHandle::Attached { project_root, .. } => project_root.clone(),
        DaemonHandle::Owned { .. } => std::env::current_dir()?,
    };
    let home_dir = dirs::home_dir();
    let right_prompt = crate::theme::right_prompt_context(
        &theme,
        &project_root,
        home_dir.as_deref(),
        session_id.as_str(),
    );
    let completions = settings
        .completions
        .iter()
        .map(|(prefix, spec)| {
            tau_cli_term::CompletionRule::parse(prefix.clone(), spec).ok_or_else(|| {
                CliError::Participant(format!("invalid completion rule `{prefix}: {spec}`"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let completion_rules = tau_cli_term::CompletionRules::new(completions);
    let bindings = prompt_bindings(&settings);
    let cli_state =
        path_tau_config_settings::CliState::load_with_default(&dirs, settings.default_state());
    let prompt_history = PromptHistoryStore::new(&dirs);
    let input_history = load_initial_prompt_history(&prompt_history);
    let terminal_options = terminal_options_from_settings(&settings, &cli_state);
    let (mut term, handle) = HighTerm::new_with_completion_rules_and_data(
        prompt,
        commands,
        theme.clone(),
        bindings,
        input_history,
        completion_rules,
        terminal_options,
        completion_data.clone(),
    )?;
    markers.apply_prompt(&handle, &theme, None);
    handle.set_sensitive_prompt_policy(redact_sensitive_draft);
    handle.set_display_only_actions(DISPLAY_ONLY_ACTIONS);
    let cold_attach_redraw = attach.then(|| handle.suppress_redraws());
    *input_shutdown_handle.lock().expect(MUTEX_POISONED) = Some(handle.clone());
    if remote_disconnected.load(Ordering::Acquire) {
        handle.request_input_shutdown();
    }
    handle.set_right_prompt(right_prompt);
    handle.set_prompt_scroll_indicator(cli_state.show_prompt_scroll_indicator);
    handle.set_redraw_history_size(cli_state.redraw_history_size);
    // Show logo if enabled.
    if settings.show_logo {
        handle.print_output(
            "banner",
            tau_cli_term::StyledBlock::new(build_banner(&theme)),
        );
    }
    if tau_proto::NoticeLevel::Info.visible_at(cli_state.notice_level) {
        handle.print_output(
            "ui-dir",
            ui_dir_block(&theme, &markers.status_update, ui_logging.dir()),
        );
    }

    handle.redraw();
    let draft_handle: DraftHandle = Arc::new((
        Mutex::new(DraftSlot {
            send_content: settings.send_prompt_draft_content,
            ..DraftSlot::default()
        }),
        Condvar::new(),
    ));
    let active_session_state = Arc::new(Mutex::new(session_id.to_owned()));

    // Event renderer thread — drains the channel and renders via
    // the thread-safe TermHandle.
    let renderer_handle = handle.clone();
    let renderer_rx = event_rx;
    // Pre-build the renderer so we can grab its shared state handles
    // for the input loop. CLI config provides the default UI toggle values;
    // persisted `cli.json` state overrides them so `:set show-*` changes
    // survive restarts.
    let mut renderer = EventRenderer::new_with_state(
        renderer_handle,
        completion_data.clone(),
        theme.clone(),
        cli_state,
        dirs.clone(),
        markers.clone(),
    );
    renderer.set_cold_attach_redraw(cold_attach_redraw);
    renderer.set_started_session(!attach);
    if !attach && matches!(session_status, SessionLaunchStatus::New) {
        renderer.mark_fresh_session_launch();
    }
    if explicit_startup_role {
        renderer.claim_explicit_startup_role();
    }
    renderer.set_harness_protocol_version(harness_protocol_version);
    renderer.set_startup_profile_selection(startup_profile);
    renderer.set_osc8_links(settings.osc8_links);
    renderer.set_draft_retargeter(draft_handle.clone(), active_session_state.clone());
    renderer.set_right_prompt_paths(project_root, home_dir);
    renderer.set_action_state(action_state.clone());
    completion_data.set_arg_completer(
        tau_cli_term::CommandName::new(":skill"),
        renderer.skill_arg_completer(),
    );
    let tool_timer = ToolTimerNotifier::new();
    renderer.set_tool_timer(tool_timer.clone());
    let timer_tx = event_tx.clone();
    let timer_state = tool_timer.inner();
    let timer_thread = std::thread::spawn(move || tool_timer_loop(timer_state, timer_tx));
    // Register `:set`'s context-aware arg completer. The first-arg
    // menu shows each setting's *current* value (read through the
    // renderer's shared mirror), and the second-arg menu shows
    // value-with-meaning for the selected setting.
    completion_data.set_arg_completer(
        tau_cli_term::CommandName::new(":set"),
        build_set_arg_completer(renderer.cli_state_mirror()),
    );
    let agent_in_progress = renderer.agent_in_progress_state();
    let fast_service_tier_state = renderer.fast_service_tier_state();
    let current_role_state = renderer.current_role_state();
    let current_agent_state = renderer.current_agent_state();
    let known_agents = renderer.known_agents();
    let agent_display_names = renderer.agent_display_names();
    let agent_completion_statuses = renderer.agent_completion_statuses();
    let agent_navigation = renderer.agent_navigation();
    let ephemeral_agents = renderer.ephemeral_agents();
    let agent_estimated_api_costs = renderer.agent_estimated_api_costs();
    let input_routing = InputRoutingState::new(
        current_agent_state.clone(),
        known_agents.clone(),
        agent_navigation,
        ephemeral_agents.clone(),
    );
    completion_data.set_arg_completer(
        tau_cli_term::CommandName::new(":agent"),
        build_agent_arg_completer(
            input_routing.clone(),
            agent_display_names.clone(),
            agent_completion_statuses,
        ),
    );
    completion_data
        .set_agent_mention_completer(build_agent_mention_completer(input_routing.clone()));
    let edit_prompt_completion = EditPromptCompletion::new(
        handle.clone(),
        input_routing.clone(),
        conversation_agents_dir(&dirs),
    );
    for command in [PROMPT_RESPOND, PROMPT_EXPORT_CLIPBOARD] {
        completion_data.set_arg_completer(
            tau_cli_term::CommandName::new(command),
            edit_prompt_completion.completer(),
        );
    }
    completion_data.set_remote_completer(shell_completion.completer(
        shell_client.clone(),
        input_routing.clone(),
        handle.clone(),
    ));
    let session_completion = SessionCompletion::new(session_id.clone(), handle.clone());
    completion_data.set_arg_completer(
        tau_cli_term::CommandName::new(BLOB_EXPORT_CLIPBOARD),
        clipboard_export.completer(
            handle.clone(),
            blob_rpc::supported(harness_protocol_version),
        ),
    );
    completion_data.set_arg_completer(
        tau_cli_term::CommandName::new(BLOB_EDIT),
        clipboard_export.completer(
            handle.clone(),
            blob_rpc::supported(harness_protocol_version),
        ),
    );
    completion_data.set_session_completer(session_completion.completer());
    completion_data.set_arg_completer(
        tau_cli_term::CommandName::new(":theme"),
        build_theme_arg_completer(dirs.clone()),
    );
    let roles_available = renderer.roles_available();
    let custom_prompts = renderer.custom_prompts();
    let role_groups_available = renderer.role_groups_available();
    let role_group_memory = renderer.role_group_memory();
    let editor_context = renderer.editor_context();
    term.set_editor_context_handle(editor_context.clone());
    let renderer_ui_io_meter = ui_io_meter.clone();
    let renderer_thread = spawn_renderer_thread(
        renderer,
        session_id.clone(),
        UiAlertListener::bind()
            .inspect_err(|error| {
                tracing::warn!(%error, "could not register live cross-session UI warnings");
            })
            .ok(),
        completion_data.clone(),
        handle.clone(),
        renderer_ui_io_meter,
        remote_rx,
        renderer_rx,
        remote_admitted,
        renderer_arbiter,
        renderer_wake_rx,
        delivery_memory.clone(),
        queued_remote_items,
        renderer_byte_budget,
        shell_client.clone(),
        shell_admission.clone(),
        shell_completion.clone(),
        writer.clone(),
        LocalTerminalOutput::new(handle.clone(), theme.clone(), markers.clone()),
        remote_disconnected.clone(),
    );
    let initial_quit_disposition =
        await_initial_quit_disposition(&initial_quit_applied_rx, UI_SESSION_ADMISSION_TIMEOUT);
    if attach {
        let roster_tx = event_tx.clone();
        let roster_socket = harness_socket_path.clone();
        let roster_session_id = session_id.clone();
        spawn_optional_attach_roster(
            move || {
                crate::list_agents::request_at_socket(
                    &roster_socket,
                    &roster_session_id,
                    tau_proto::SessionAgentListScope::History,
                )
                .map_err(|error| error.to_string())
            },
            move |result| {
                let _ = roster_tx.send(RendererCmd::AttachRoster { result });
            },
        );
    }

    // Spawn the prompt-draft debounce thread. The input loop signals
    // it on every `BufferChanged` event with the latest buffer
    // contents; the thread coalesces a typing burst into one
    // `UiPromptDraft` per `DRAFT_DEBOUNCE` window and sends it on the
    // shared writer.
    let debounce_thread = {
        let handle = draft_handle.clone();
        let writer = writer.clone();
        std::thread::spawn(move || debounce_loop(handle, writer))
    };

    // Terminal input loop — shares the writer with the debounce
    // thread via `WriterHandle`. Theme clone is for printing local
    // validation errors (e.g. `:role engineer effort foo`) through the same
    // TermHandle as remote events, so they don't garble the TUI like
    // `eprintln!` would.
    let mut active_session_id = session_id.to_owned();
    let input_result = initial_quit_disposition.and_then(|()| {
        tracing::info!(target: "tau_cli::ui", "terminal UI input ready");
        terminal_input_loop(
            &mut term,
            &writer,
            &mut active_session_id,
            TerminalInputLoopCtx {
                shell_client,
                shell_admission: shell_admission.clone(),
                paste_upload: paste_upload.clone(),
                clipboard_export: clipboard_export.clone(),
                blob_edit: blob_edit.clone(),
                quit_results: quit_result_rx.clone(),
                fast_service_tier_state,
                current_role_state,
                routing: input_routing,
                roles_available,
                role_groups_available,
                role_group_memory,
                theme,
                dirs: dirs.clone(),
                markers,
                agent_in_progress,
                remote_disconnected: remote_disconnected.clone(),
                subscription_handoff,
                renderer_tx: event_tx,
                active_session_state,
                editor_context,
                action_state,
                draft_handle: draft_handle.clone(),
                prompt_history,
                custom_prompts,
                ui_io_meter: ui_io_meter.clone(),
                harness_socket_path,
                agent_estimated_api_costs,
                harness_protocol_version,
            },
        )
    });
    shell_admission.set_paused(true);
    let (exit, attachment_error) = match input_result {
        Ok(exit) => (exit, None),
        Err(error) => (InputLoopExit::from_error(&error), Some(error)),
    };

    tool_timer.stop();
    let _ = timer_thread.join();

    // Tell the debounce thread to exit and wait for it so we don't
    // race with the disconnect below (the thread might otherwise
    // emit one final draft on the closing socket and trip an `EPIPE`).
    {
        let (mtx, cv) = &*draft_handle;
        let mut g = locked(mtx);
        g.done = true;
        cv.notify_all();
    }
    let _ = debounce_thread.join();

    if let Some(CliError::ForegroundOwnershipUnconfirmed { diagnostic, .. }) = &attachment_error {
        ui_logging.write_foreground_restoration_failure(*diagnostic);
    }

    let disposition = request_ui_exit(
        exit,
        &writer,
        &locked(&quit_result_rx),
        remote_disconnected.load(Ordering::Acquire),
    );
    let reason = shutdown_ui_connection(
        writer,
        shutdown,
        socket_reader,
        renderer_thread,
        exit,
        local_disconnect_started,
    );
    paste_upload.stop();
    clipboard_export.stop();
    blob_edit.stop();
    let _ = paste_worker.join();
    let _ = clipboard_worker.join();
    drop(session_completion);
    drop(edit_prompt_completion);
    // HighTerm owns raw mode and performs its final repaint on Drop. Joining
    // renderer workers alone does not restore the terminal.
    drop(term);
    let outcome = finish_daemon_for_exit(disposition, daemon, peer_exit);
    // Renderer joins and raw-terminal cleanup precede the sole final status
    // line.
    match outcome {
        Ok(message) => eprintln!("{message}: {session_id}"),
        Err(message) => eprintln!("Session exit unconfirmed: {session_id}: {message}"),
    }

    tracing::info!(target: "tau_cli::ui", reason, "terminal UI exiting");

    attachment_error.map_or(Ok(()), Err)
}

/// Runs optional attach-roster metadata work away from terminal and renderer
/// startup, then publishes its bounded result if the UI still exists.
fn spawn_optional_attach_roster<Lookup, Publish>(
    lookup: Lookup,
    publish: Publish,
) -> std::thread::JoinHandle<()>
where
    Lookup: FnOnce() -> Result<Vec<tau_proto::SessionAgentListEntry>, String> + Send + 'static,
    Publish: FnOnce(Result<Vec<tau_proto::SessionAgentListEntry>, String>) + Send + 'static,
{
    std::thread::spawn(move || publish(lookup()))
}

/// Fold shell observations and start initial discovery after replay has been
/// rendered, so its reply deadline does not include the history backlog.
fn observe_shell_delivery(
    client: &mut tau_shell_interaction::Client,
    discovery_session: &mut Option<&SessionId>,
    event: &Event,
    publisher: Option<&tau_proto::EventPublisher>,
    replay: bool,
) -> tau_shell_interaction::ClientUpdate {
    let mut update = client.observe_parts(event, publisher, replay);
    if !replay
        && let Event::SessionReplayComplete(complete) = event
        && complete.error.is_none()
        && *discovery_session == Some(&complete.session_id)
    {
        *discovery_session = None;
        update.requests.push(client.discover());
    }
    update
}

/// Starts the renderer worker after command queues and shared accounting are
/// ready.
#[allow(clippy::too_many_arguments)]
fn spawn_renderer_thread(
    renderer: EventRenderer,
    local_session: tau_proto::SessionId,
    ui_alerts: Option<UiAlertListener>,
    completion_data: tau_cli_term::CompletionData,
    completion_handle: tau_cli_term::TermHandle,
    renderer_ui_io_meter: UiIoMeter,
    remote_rx: mpsc::Receiver<RendererCmd>,
    renderer_rx: renderer_scheduler::LocalRendererReceiver,
    remote_admitted: Arc<path_std_sync_atomic::AtomicU64>,
    renderer_arbiter: Arc<Mutex<()>>,
    renderer_wake_rx: tau_blocking_notify_channel::Receiver,
    delivery_memory: Option<Arc<DeliveryMemoryTracker>>,
    queued_remote_items: Arc<path_std_sync_atomic::AtomicUsize>,
    renderer_byte_budget: Arc<RendererByteBudget>,
    shell_client: Arc<Mutex<tau_shell_interaction::Client>>,
    shell_admission: Arc<ShellAdmission>,
    shell_completion: shell_completion::ShellCompletion,
    writer: WriterHandle,
    shell_output: LocalTerminalOutput,
    remote_disconnected: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut renderer = renderer;
        let mut shell_discovery_session = Some(&local_session);
        let mut ui_io_tracker = UiIoTracker::new(renderer_ui_io_meter);
        let mut scheduler = RendererCommandScheduler::new(
            remote_rx,
            renderer_rx,
            remote_admitted,
            renderer_arbiter,
            renderer_wake_rx,
            delivery_memory.clone(),
        );
        loop {
            let cmd = scheduler.recv_timeout(ui_io_tracker.recv_timeout());
            let sampled = match cmd {
                Ok(cmd) => {
                    match cmd {
                        RendererCmd::Remote {
                            event,
                            publisher,
                            replay,
                            presentation,
                            abandoned_shell_starts,
                            recorded_at,
                            delivery_id,
                            queue_bytes,
                            enqueued_at,
                            folded_frames,
                        } => {
                            let folded_delivery_ids = begin_remote_memory_handler(
                                delivery_memory.as_deref(),
                                delivery_id,
                                &folded_frames,
                            );
                            release_remote_queue_frames(
                                RendererQueueFrame {
                                    delivery_id,
                                    queue_bytes,
                                    enqueued_at,
                                },
                                folded_frames,
                                &queued_remote_items,
                                &renderer_byte_budget,
                                |_| {},
                            );
                            renderer.abandon_shell_starts(&abandoned_shell_starts);
                            let update = {
                                let mut client = shell_client.lock().expect(MUTEX_POISONED);
                                let update = observe_shell_delivery(
                                    &mut client,
                                    &mut shell_discovery_session,
                                    &event,
                                    publisher.as_ref(),
                                    replay,
                                );
                                if let Some(name) = &update.changed_endpoint {
                                    shell_completion.inventory_changed(
                                        &client,
                                        name.as_str(),
                                        &completion_handle,
                                    );
                                }
                                update
                            };
                            for (context, target, candidates) in update.completions {
                                shell_completion.observe(
                                    context,
                                    target,
                                    candidates,
                                    &completion_handle,
                                );
                            }
                            for request in update.requests {
                                if let Err(error) = send_frame(
                                    &writer,
                                    &tau_shell_interaction::request_message(&request),
                                ) {
                                    shell_output.command_feedback(&format!(
                                        "shell discovery send failed: {error}"
                                    ));
                                }
                            }
                            for diagnostic in update.diagnostics {
                                shell_output.command_feedback(&diagnostic);
                            }
                            for projection in update.events {
                                renderer.handle_socket_delivery(
                                    &projection,
                                    recorded_at,
                                    delivery_id,
                                );
                            }
                            if let Event::UiCreateAgentResult(result) = &*event
                                && let Some((id, command)) = renderer.take_created_shell(result)
                                && let Err(error) =
                                    renderer.enqueue_interactive_shell(command, Some(id))
                            {
                                shell_output.command_feedback(error);
                            }
                            if !update.suppress_event {
                                match presentation {
                                cold_attach_stager::RendererPresentation::Ordinary => {
                                    renderer.handle_socket_delivery(
                                        &event,
                                        recorded_at,
                                        delivery_id,
                                    );
                                }
                                cold_attach_stager::RendererPresentation::Replay => {
                                    renderer.handle_replay_socket_delivery(
                                        &event,
                                        recorded_at,
                                        delivery_id,
                                    );
                                }
                                cold_attach_stager::RendererPresentation::OwnerCatchUp => {
                                    renderer.handle_owner_catch_up_socket_delivery(&event, recorded_at, delivery_id, replay);
                                }
                                cold_attach_stager::RendererPresentation::ColdAttach => {
                                    renderer.handle_cold_attach_socket_delivery(
                                        &event,
                                        recorded_at,
                                        delivery_id,
                                        replay,
                                    );
                                }
                                cold_attach_stager::RendererPresentation::StandaloneShellTerminal => {
                                    let Event::ShellCommandFinished(finished) = &*event else {
                                        unreachable!(
                                            "standalone shell presentation requires a shell terminal"
                                        );
                                    };
                                    renderer.handle_standalone_socket_shell_finished(
                                        finished,
                                        recorded_at,
                                        delivery_id,
                                    );
                                }
                                cold_attach_stager::RendererPresentation::ReconstructedToolStart {
                                    owner,
                                } => {
                                    assert!(
                                        matches!(&*event, Event::ToolStarted(started) if started.agent_id == owner),
                                        "reconstructed start presentation requires its validated owner"
                                    );
                                    renderer.handle_cold_attach_socket_delivery(
                                        &event,
                                        recorded_at,
                                        delivery_id,
                                        false,
                                    );
                                }
                                cold_attach_stager::RendererPresentation::FinishAttach {
                                    target,
                                } => {
                                    renderer.handle_attach_replay_complete_socket_delivery(
                                        &event,
                                        target,
                                        recorded_at,
                                        delivery_id,
                                    );
                                }
                            }
                            }
                            finish_remote_memory_handler(
                                delivery_memory.as_deref(),
                                delivery_id,
                                folded_delivery_ids,
                            );
                        }
                        RendererCmd::RemoteDisconnect {
                            reason,
                            delivery_id,
                            queue_bytes,
                            enqueued_at,
                        } => {
                            begin_disconnect_memory(delivery_memory.as_deref(), delivery_id);
                            let queue_items =
                                queued_remote_items.fetch_sub(1, Ordering::AcqRel) - 1;
                            let remaining_bytes = renderer_byte_budget.release(queue_bytes);
                            tracing::trace!(
                                target: "tau_cli::frontend_progress",
                                delivery_id = delivery_id.get(),
                                queue_age_ms = enqueued_at.elapsed().as_millis(),
                                queue_items,
                                queue_bytes = remaining_bytes,
                                "remote disconnect dequeued"
                            );
                            renderer.handle_disconnect(reason);
                            let discarded = renderer.close_interactive_shell_queue();
                            if discarded != 0 {
                                shell_output.command_feedback(&format!(
                                    "{discarded} queued shell command(s) were not sent"
                                ));
                            }
                            finish_disconnect_memory(delivery_memory.as_deref(), delivery_id);
                        }
                        RendererCmd::SubmitShell {
                            submission,
                            agent_id,
                        } => {
                            if let Err(error) =
                                renderer.enqueue_interactive_shell(submission, agent_id)
                            {
                                shell_output.command_feedback(error);
                            }
                        }
                        RendererCmd::CancelShell { agent_id } => cancel_interactive_shell(
                            &mut renderer,
                            &shell_client,
                            &writer,
                            &shell_output,
                            agent_id.as_ref(),
                        ),
                        RendererCmd::LoadResult(result) => {
                            shell_output.command_feedback(&format!(
                                "agent load {}: {}",
                                result.request.agent_id,
                                result.outcome.as_str()
                            ));
                        }
                        RendererCmd::UiQuitDispositionChanged {
                            disposition,
                            initial_applied,
                        } => {
                            update_ui_quit_completion_descriptions(&completion_data, disposition);
                            completion_handle.request_completion_refresh();
                            if let Some(applied) = initial_applied {
                                let _ = applied.send(Ok(()));
                            }
                        }
                        RendererCmd::Set { name, value } => renderer.apply_setting(&name, &value),
                        RendererCmd::ToggleVerboseMode => renderer.toggle_verbose_mode(),
                        RendererCmd::SwitchAgent {
                            agent_id,
                            intent_epoch,
                        } => {
                            renderer.apply_claimed_agent(agent_id, intent_epoch);
                        }
                        RendererCmd::SetEmptyTarget {
                            intent_epoch,
                            target,
                        } => {
                            renderer.apply_claimed_empty_target(intent_epoch, target);
                        }
                        RendererCmd::SetTheme { theme } => renderer.apply_theme(theme),
                        RendererCmd::ShowSessionStats => renderer.show_session_token_stats(),
                        RendererCmd::ShowProviderUsage => renderer.show_provider_usage(
                            tau_proto::UnixMillis::new(crate::event_renderer::unix_time_millis()),
                        ),
                        RendererCmd::ActionInvoked {
                            invocation_id,
                            owner_agent_id,
                        } => renderer.record_action_invocation(invocation_id, owner_agent_id),
                        RendererCmd::ToolTimerTick => renderer.handle_tool_timer_tick(),
                        RendererCmd::AttachRoster { result } => match result {
                            Ok(entries) => renderer.show_attach_roster(&entries),
                            Err(error) => renderer.show_attach_roster_error(&error),
                        },
                    }
                    ui_io_tracker.sample_if_due(&mut renderer)
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    ui_io_tracker.sample_now(&mut renderer);
                    true
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            // Reuse the UI's one-second idle wake; draining a bounded batch
            // leaves room for input and ordinary transcript rendering.
            if sampled {
                renderer.expire_attention(Instant::now());
            }
            if sampled && let Some(listener) = &ui_alerts {
                for alert in std::iter::from_fn(|| listener.try_recv()).take(32) {
                    renderer.show_live_ui_alert(&local_session, alert);
                }
            }
            // Busy streams must not starve acceptance deadlines.
            for diagnostic in shell_client
                .lock()
                .expect(MUTEX_POISONED)
                .tick()
                .diagnostics
            {
                shell_output.command_feedback(&diagnostic);
            }
            if renderer.has_waiting_interactive_shell()
                && !remote_disconnected.load(Ordering::Acquire)
            {
                advance_interactive_shell(
                    &mut renderer,
                    &shell_admission,
                    &shell_client,
                    &writer,
                    &shell_output,
                );
            }
        }
        renderer.close_interactive_shell_queue();
    })
}

/// Loads persisted history without letting an unavailable history file prevent
/// UI startup.
pub(crate) fn load_initial_prompt_history(store: &PromptHistoryStore) -> Vec<String> {
    match store.load() {
        Ok(history) => history,
        Err(error) => {
            tracing::warn!(target: "tau_cli::ui", %error, "failed to load persistent prompt history");
            Vec::new()
        }
    }
}

/// Loads terminal settings and their selected theme, retaining distinct startup
/// errors.
fn load_terminal_configuration(
    dirs: &path_tau_config_settings::TauDirs,
) -> Result<(path_tau_config_settings::CliSettings, tau_themes::Theme), CliError> {
    let settings = tau_config::settings::load_cli_settings_in(dirs)
        .map_err(|error| CliError::Participant(format!("cli.yaml failed to parse:\n{error}")))?;
    let theme = crate::theme::select_theme(dirs, settings.theme.clone())
        .map_err(|error| CliError::Participant(format!("cli theme failed to load:\n{error}")))?;
    Ok((settings, theme))
}

/// Translates static CLI settings into the immutable raw-terminal policy.
pub(crate) fn terminal_options_from_settings(
    settings: &path_tau_config_settings::CliSettings,
    state: &path_tau_config_settings::CliState,
) -> tau_cli_term::TerminalOptions {
    tau_cli_term::TerminalOptions {
        helix_dpc: state.editing_mode() == path_tau_config_settings::EditingMode::HelixDpc,
        cursor_shape: if settings.bar_cursor {
            tau_cli_term::CursorShape::Bar
        } else {
            tau_cli_term::CursorShape::Block
        },
        mouse: settings.mouse,
    }
}

/// Starts or attaches the daemon and establishes process-local UI logging.
fn start_chat_daemon(
    session_id: &tau_proto::SessionId,
    attach: bool,
    session_status: SessionLaunchStatus,
    startup_role: Option<&str>,
    cli_overrides: DaemonCliOverrides<'_>,
    ephemeral: bool,
) -> Result<
    (
        Option<tau_config::settings::ProfileSelection>,
        ui_logging::UiLogging,
        DaemonHandle,
        Instant,
    ),
    CliError,
> {
    let startup_profile = match cli_overrides.config_source {
        HarnessConfigSource::Discovered(profile) if !attach => profile.cloned(),
        _ => None,
    };
    let state_dir = tau_session_inspect::default_state_dir();
    let ui_logging = if ephemeral {
        ui_logging::init_ephemeral()
    } else {
        ui_logging::init(&state_dir)?
    };
    tracing::info!(
        target: "tau_cli::ui",
        ui_id = ui_logging.ui_id(),
        ui_dir = %ui_logging.dir().display(),
        log_path = %ui_logging.log_path().display(),
        session_id = %session_id,
        attach,
        "terminal UI starting"
    );
    let startup_started_at = Instant::now();
    let storage_mode = storage_mode_from_ephemeral(ephemeral);
    let daemon_output = (!attach)
        .then(|| daemon_output_for_chat_session(session_id.as_str(), storage_mode, session_status))
        .transpose()?;
    let daemon = resolve_daemon(
        attach,
        session_id.as_str(),
        session_status,
        daemon_output,
        startup_role,
        cli_overrides,
        storage_mode,
    )?;
    Ok((startup_profile, ui_logging, daemon, startup_started_at))
}

/// Starts the socket-to-renderer worker after all shared queue state is
/// initialized.
#[allow(clippy::too_many_arguments)]
fn spawn_socket_reader(
    socket_reader_input: crate::ui_client::UiInputReader,
    attach: bool,
    remote_tx: RemoteRendererSender,
    socket_renderer_byte_budget: Arc<RendererByteBudget>,
    socket_queued_remote_items: Arc<path_std_sync_atomic::AtomicUsize>,
    socket_remote_admitted: Arc<path_std_sync_atomic::AtomicU64>,
    socket_renderer_arbiter: Arc<Mutex<()>>,
    socket_input_shutdown: Arc<Mutex<Option<tau_cli_term::TermHandle>>>,
    socket_initial_quit_applied: InitialQuitProjection,
    socket_remote_disconnected: Arc<AtomicBool>,
    subscription_handoff: Arc<Mutex<SubscriptionHandoff>>,
    socket_ui_io_meter: UiIoMeter,
    socket_local_disconnect_started: Arc<AtomicBool>,
    socket_delivery_memory: Option<Arc<DeliveryMemoryTracker>>,
    quit_result_tx: mpsc::Sender<tau_proto::UiQuitResult>,
    paste_upload: paste_upload::PasteUpload,
    clipboard_export: clipboard_export::ClipboardExport,
    blob_edit: blob_edit::BlobEdit,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut cold_attach_stager = if attach {
            ColdAttachStager::staging()
        } else {
            ColdAttachStager::pass_through()
        };
        let next_delivery_id = path_std_cell::Cell::new(1_u64);
        let allocate_delivery_id = || allocate_renderer_delivery_id(&next_delivery_id);
        let notify_disconnect =
            |reason: Option<String>, delivery_id: RendererDeliveryId, queue_bytes: usize| {
                blob_edit.stop();
                socket_remote_disconnected.store(true, Ordering::Release);
                complete_initial_quit_projection(
                    &socket_initial_quit_applied,
                    Err(reason
                        .clone()
                        .unwrap_or_else(|| "harness connection closed".to_owned())),
                );
                if let Some(handle) = socket_input_shutdown
                    .lock()
                    .expect(MUTEX_POISONED)
                    .as_ref()
                    .cloned()
                {
                    handle.request_input_shutdown();
                }
                let enqueue_started = Instant::now();
                tracing::trace!(
                    target: "tau_cli::frontend_progress",
                    delivery_id = delivery_id.get(),
                    frame_bytes = queue_bytes,
                    "remote disconnect admission started"
                );
                socket_renderer_byte_budget.acquire(queue_bytes);
                let queued_items = socket_queued_remote_items.fetch_add(1, Ordering::AcqRel) + 1;
                {
                    let _guard = socket_renderer_arbiter.lock().expect(MUTEX_POISONED);
                    socket_remote_admitted.fetch_add(1, Ordering::AcqRel);
                }
                let cmd = RendererCmd::RemoteDisconnect {
                    reason,
                    delivery_id,
                    queue_bytes,
                    enqueued_at: Instant::now(),
                };
                if remote_tx.send(cmd).is_err() {
                    socket_renderer_byte_budget.release(queue_bytes);
                    socket_queued_remote_items.fetch_sub(1, Ordering::AcqRel);
                    if let Some(memory) = &socket_delivery_memory {
                        memory.release(delivery_id);
                    }
                } else {
                    if let Some(memory) = &socket_delivery_memory {
                        memory.transition(delivery_id, DeliveryMemoryCut::RendererFifo);
                    }
                    tracing::trace!(
                        target: "tau_cli::frontend_progress",
                        delivery_id = delivery_id.get(),
                        enqueue_wait_us = enqueue_started.elapsed().as_micros(),
                        frame_bytes = queue_bytes,
                        queue_items = queued_items,
                        "remote disconnect enqueued"
                    );
                }
            };
        let drain_staging = |stager: &mut ColdAttachStager| {
            let retained_before = socket_delivery_memory
                .as_ref()
                .map(|_| stager.retained_delivery_ids())
                .unwrap_or_default();
            let deliveries = stager.finish_before_disconnect();
            release_filtered_cold_memory(
                socket_delivery_memory.as_deref(),
                retained_before,
                &deliveries,
            );
            let mut deliveries = deliveries.into_iter();
            while let Some(delivery) = deliveries.next() {
                if !enqueue_remote_delivery(
                    delivery,
                    socket_delivery_memory.as_deref(),
                    &remote_tx,
                    &socket_renderer_byte_budget,
                    &socket_queued_remote_items,
                    &socket_renderer_arbiter,
                    &socket_remote_admitted,
                ) {
                    complete_initial_quit_projection(
                        &socket_initial_quit_applied,
                        Err("renderer stopped before draining initial UI state".to_owned()),
                    );
                    if let Some(memory) = &socket_delivery_memory {
                        for not_enqueued in deliveries {
                            memory.release(not_enqueued.delivery_id);
                        }
                    }
                    return false;
                }
            }
            true
        };
        let mut reader = socket_reader_input;
        let mut occurrences = replay_occurrences::ReplayOccurrences::default();
        loop {
            let delivery_id = allocate_delivery_id();
            let read_started = Instant::now();
            tracing::trace!(
                target: "tau_cli::frontend_progress",
                delivery_id = delivery_id.get(),
                "socket read and decode started"
            );
            match reader.read_message_with_size() {
                Ok(Some(decoded)) => {
                    if let Some(delivery_memory) = &socket_delivery_memory {
                        delivery_memory.observe_decode(
                            delivery_id,
                            &decoded.message,
                            decoded.encoded_bytes,
                        );
                    }
                    let message = decoded.message;
                    locked(&subscription_handoff).observe(&message);
                    let frame_bytes = decoded.encoded_bytes;
                    let read_elapsed = read_started.elapsed();
                    let queue_bytes = usize::try_from(frame_bytes.get()).unwrap_or(usize::MAX);
                    tracing::trace!(
                        target: "tau_cli::frontend_progress",
                        delivery_id = delivery_id.get(),
                        read_decode_us = read_elapsed.as_micros(),
                        frame_bytes = queue_bytes,
                        "socket frame read and decoded"
                    );
                    socket_ui_io_meter.record_downlink_frame_bytes(&message, frame_bytes);
                    let deliveries = match message {
                        HarnessOutputMessage::BlobResult(result) => {
                            if queue_bytes <= tau_proto::BLOB_FRAME_BYTES
                                && let Some(result) = clipboard_export.deliver(*result)
                                && let Some(result) = blob_edit.deliver(result)
                            {
                                paste_upload.deliver(result);
                            }
                            if let Some(memory) = &socket_delivery_memory {
                                memory.release(delivery_id);
                            }
                            continue;
                        }
                        HarnessOutputMessage::Deliver(delivery) => {
                            let Some(delivery) = occurrences
                                .admit(&delivery)
                                .then(|| {
                                    renderer_event_from_delivery(delivery, queue_bytes, delivery_id)
                                })
                                .flatten()
                            else {
                                if let Some(memory) = &socket_delivery_memory {
                                    memory.release(delivery_id);
                                }
                                continue;
                            };
                            admit_cold_delivery(
                                &mut cold_attach_stager,
                                delivery,
                                socket_delivery_memory.as_deref(),
                            )
                        }
                        HarnessOutputMessage::LoadSessionAgentResult(result) => {
                            if let Some(memory) = &socket_delivery_memory {
                                memory.release(delivery_id);
                            }
                            {
                                let _guard = socket_renderer_arbiter.lock().expect(MUTEX_POISONED);
                                socket_remote_admitted.fetch_add(1, Ordering::AcqRel);
                            }
                            if remote_tx.send(RendererCmd::LoadResult(result)).is_err() {
                                return;
                            }
                            continue;
                        }
                        HarnessOutputMessage::UiQuitResult(disposition) => {
                            let _ = quit_result_tx.send(disposition);
                            if let Some(memory) = &socket_delivery_memory {
                                memory.release(delivery_id);
                            }
                            continue;
                        }
                        HarnessOutputMessage::UiQuitDispositionChanged(change) => {
                            let initial_applied = socket_initial_quit_applied
                                .lock()
                                .expect(MUTEX_POISONED)
                                .take();
                            if let Err(initial_applied) = enqueue_remote_quit_disposition(
                                change.disposition,
                                initial_applied,
                                &remote_tx,
                                &socket_renderer_arbiter,
                                &socket_remote_admitted,
                            ) {
                                if let Some(applied) = initial_applied {
                                    let _ = applied.send(Err(
                                        "renderer stopped before applying quit disposition"
                                            .to_owned(),
                                    ));
                                }
                                if let Some(memory) = &socket_delivery_memory {
                                    memory.release(delivery_id);
                                }
                                return;
                            }
                            if let Some(memory) = &socket_delivery_memory {
                                memory.release(delivery_id);
                            }
                            continue;
                        }
                        HarnessOutputMessage::Disconnect(d) => {
                            if socket_local_disconnect_started.load(Ordering::Acquire) {
                                if let Some(memory) = &socket_delivery_memory {
                                    memory.release(delivery_id);
                                }
                                return;
                            }
                            if !drain_staging(&mut cold_attach_stager) {
                                if let Some(memory) = &socket_delivery_memory {
                                    memory.release(delivery_id);
                                }
                                return;
                            }
                            notify_disconnect(d.reason, delivery_id, queue_bytes);
                            return;
                        }
                        _ => {
                            if let Some(memory) = &socket_delivery_memory {
                                memory.release(delivery_id);
                            }
                            continue;
                        }
                    };
                    for delivery in deliveries {
                        if !enqueue_remote_delivery(
                            delivery,
                            socket_delivery_memory.as_deref(),
                            &remote_tx,
                            &socket_renderer_byte_budget,
                            &socket_queued_remote_items,
                            &socket_renderer_arbiter,
                            &socket_remote_admitted,
                        ) {
                            complete_initial_quit_projection(
                                &socket_initial_quit_applied,
                                Err("renderer stopped before applying quit disposition".to_owned()),
                            );
                            return;
                        }
                    }
                }
                Ok(None) => {
                    if !socket_local_disconnect_started.load(Ordering::Acquire) {
                        if !drain_staging(&mut cold_attach_stager) {
                            return;
                        }
                        notify_disconnect(
                            Some("harness connection closed".to_owned()),
                            delivery_id,
                            0,
                        );
                    }
                    return;
                }
                Err(error) => {
                    if !socket_local_disconnect_started.load(Ordering::Acquire) {
                        tracing::warn!(target: "tau_cli::ui", %error, "socket reader exiting");
                        if !drain_staging(&mut cold_attach_stager) {
                            return;
                        }
                        notify_disconnect(
                            Some(format!("harness connection error: {error}")),
                            delivery_id,
                            0,
                        );
                    }
                    return;
                }
            }
        }
    })
}

/// Performs the blocking admission read on an owned thread, retaining its
/// buffered reader for normal delivery and bounding a peer that withholds ACK.
fn await_ui_session_admission(
    read_stream: Box<dyn Read + Send>,
    expected_session_id: tau_proto::SessionId,
    shutdown_stream: Option<&UnixStream>,
    timeout: Duration,
) -> Result<crate::ui_client::UiSessionAdmission, CliError> {
    let reader = PeerInputReader::new(read_stream);
    crate::ui_client::await_ui_session_admission_with_version(
        reader,
        expected_session_id,
        shutdown_stream.and_then(|stream| stream.try_clone().ok()),
        timeout,
    )
    .map_err(CliError::Io)
}

/// How the input loop ended. Controls daemon disposition on exit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputLoopExit {
    /// User typed `:quit`/`:q`, hit Ctrl-D, or the socket dropped; the
    /// harness's current lifetime policy decides whether the session
    /// survives.
    Quit,
    /// Explicit detach has been acknowledged before leaving the input loop.
    Detach,
    /// User typed `:quit-session` and sent the canonical shutdown request.
    QuitSession,
    /// Foreground ownership is unconfirmed, so only this attachment may exit.
    ForegroundOwnershipUnconfirmed,
    /// Terminal output failed, so only this attachment may exit.
    TerminalOutputFailed,
}

impl InputLoopExit {
    /// Attachment-local failures must preserve the session for reattachment.
    fn from_error(error: &CliError) -> Self {
        match error {
            CliError::ForegroundOwnershipUnconfirmed { .. } => Self::ForegroundOwnershipUnconfirmed,
            CliError::TerminalOutputFailed(_) => Self::TerminalOutputFailed,
            _ => Self::Quit,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Detach => "detach",
            Self::QuitSession => "quit-session",
            Self::ForegroundOwnershipUnconfirmed => "foreground-ownership-unconfirmed",
            Self::TerminalOutputFailed => "terminal-output-failed",
        }
    }

    fn detaches(self) -> bool {
        matches!(
            self,
            Self::Detach | Self::ForegroundOwnershipUnconfirmed | Self::TerminalOutputFailed
        )
    }
}

fn shutdown_ui_connection(
    writer: WriterHandle,
    shutdown: UiTransportShutdown,
    socket_reader: std::thread::JoinHandle<()>,
    renderer_thread: std::thread::JoinHandle<()>,
    exit: InputLoopExit,
    local_disconnect_started: Arc<AtomicBool>,
) -> &'static str {
    let reason = exit.reason();
    local_disconnect_started.store(true, Ordering::Release);

    // Drop the writer, then actively cancel the read transport so the reader
    // cannot wait on a daemon that intentionally survives detach.
    drop(writer);
    shutdown.cancel();

    join_ui_thread(socket_reader, "socket reader");
    join_ui_thread(renderer_thread, "renderer");
    reason
}

fn join_ui_thread(handle: std::thread::JoinHandle<()>, name: &str) {
    if handle.join().is_err() {
        tracing::warn!(target: "tau_cli::ui", name, "UI worker thread panicked during shutdown");
    }
}

fn request_ui_exit(
    exit: InputLoopExit,
    writer: &WriterHandle,
    results: &mpsc::Receiver<tau_proto::UiQuitResult>,
    disconnected: bool,
) -> Option<tau_proto::UiQuitDisposition> {
    if exit == InputLoopExit::Detach {
        return Some(tau_proto::UiQuitDisposition::Detached);
    }
    if exit == InputLoopExit::QuitSession {
        // The unconditional request was sent once by the command handler.
        return Some(tau_proto::UiQuitDisposition::Terminating);
    }
    if disconnected {
        return None;
    }
    request_ui_quit(writer, results, exit.detaches())
}

/// Request a serialized harness decision; absence of a reply conveys no
/// authority to claim that detach succeeded.
fn request_ui_quit(
    writer: &WriterHandle,
    results: &mpsc::Receiver<tau_proto::UiQuitResult>,
    detach: bool,
) -> Option<tau_proto::UiQuitDisposition> {
    let request_id = crate::mint_short_id("quit");
    send_frame(
        writer,
        &HarnessInputMessage::UiQuitRequest(tau_proto::UiQuitRequest {
            request_id: request_id.clone(),
            detach,
        }),
    )
    .ok()?;
    let deadline = Instant::now() + crate::daemon::REQUESTED_DAEMON_EXIT_WAIT;
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let result = results.recv_timeout(remaining).ok()?;
        if result.request_id == request_id {
            return Some(result.disposition);
        }
        // A timed-out explicit detach may reply after the operator retries or
        // chooses another command. It cannot acknowledge that later request.
    }
}

/// Render an authoritative detach decision or confirmed process termination,
/// never successful termination inferred from an EOF or a request write.
fn finish_daemon_for_exit(
    disposition: Option<tau_proto::UiQuitDisposition>,
    daemon: DaemonHandle,
    peer_exit: Option<PeerExit>,
) -> Result<&'static str, &'static str> {
    if disposition == Some(tau_proto::UiQuitDisposition::Detached) {
        daemon.leak();
        return Ok("Session detached");
    }
    if matches!(&daemon, DaemonHandle::Owned { .. }) {
        match daemon.wait_requested_exit_or_leak(crate::daemon::REQUESTED_DAEMON_EXIT_WAIT) {
            Some(status) if status.success() => return Ok("Session terminated"),
            Some(_) => return Err("daemon exited with an error"),
            None => return Err("daemon did not confirm termination before the deadline"),
        }
    }
    daemon.leak();
    match peer_exit {
        Some(peer)
            if peer
                .wait(crate::daemon::REQUESTED_DAEMON_EXIT_WAIT)
                .unwrap_or(false) =>
        {
            Ok("Session terminated")
        }
        _ => Err("no confirmed detach acknowledgment or daemon termination"),
    }
}

fn tool_timer_loop(state: Arc<(Mutex<ToolTimerState>, Condvar)>, renderer_tx: LocalRendererSender) {
    let (mutex, cv) = &*state;
    let mut guard = locked(mutex);
    loop {
        while guard.active_tool_ids.is_empty()
            && !guard.provider_wait_active
            && !guard.quota_active
            && !guard.done
        {
            guard = cv.wait(guard).expect(MUTEX_POISONED);
        }
        if guard.done {
            return;
        }
        let interval = if guard.active_tool_ids.is_empty() && !guard.provider_wait_active {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(1)
        };
        let (next_guard, timeout) = cv.wait_timeout(guard, interval).expect(MUTEX_POISONED);
        guard = next_guard;
        if guard.done {
            return;
        }
        if (!guard.active_tool_ids.is_empty() || guard.provider_wait_active || guard.quota_active)
            && timeout.timed_out()
            && renderer_tx.send(RendererCmd::ToolTimerTick).is_err()
        {
            return;
        }
    }
}

/// Commands drained from separate remote and local renderer channels.
///
/// The bounded remote FIFO has precedence over an already-admitted prefix.
/// Local commands remain independent from socket admission, while prompt and
/// cancel uplink bypass renderer work entirely.
enum RendererCmd {
    /// Validated interactive shell input, bound to the original recipient.
    SubmitShell {
        /// Invocation and exact executor incarnation chosen by the submitter.
        submission: ShellSubmission,
        /// Selected transcript and, for `!!`, context recipient.
        agent_id: Option<tau_proto::AgentId>,
    },
    /// Interrupt shell work in the same renderer lane that sends execute.
    CancelShell {
        /// The agent owning the targeted shell work, or the no-agent composer.
        agent_id: Option<tau_proto::AgentId>,
    },
    /// Optional attach-time historical roster loaded off the startup path.
    AttachRoster {
        /// Requester-directed metadata result from the separate roster client.
        result: Result<Vec<tau_proto::SessionAgentListEntry>, String>,
    },
    /// Toggle between compact and verbose transcript presentation.
    ToggleVerboseMode,
    /// `:set <name> <value>` — validated by the input loop before send.
    Set {
        /// Registered CLI setting name.
        name: String,
        /// Validated serialized setting value.
        value: String,
    },
    /// `:agent switch <agent_id>` — switch visible known agent transcript.
    SwitchAgent {
        /// Stable local agent identity to display.
        agent_id: tau_proto::AgentId,
        /// Exact input-intent epoch authorizing this display command.
        intent_epoch: u64,
    },
    /// Show one semantic empty-input target without selecting an agent.
    SetEmptyTarget {
        /// Exact input-intent epoch authorizing this display command.
        intent_epoch: u64,
        /// Explicit overview or new-agent composer target.
        target: EmptyUiTarget,
    },
    /// `:theme <name>` — apply a theme to this UI process only.
    SetTheme {
        /// Fully resolved process-local theme.
        theme: tau_themes::Theme,
    },
    /// `:session-stats` — print flat totals after admitted remote events.
    ShowSessionStats,
    /// `:provider usage` — print the latest admitted provider quota snapshots.
    ShowProviderUsage,
    /// Dynamic extension action was invoked from the current viewed transcript.
    ActionInvoked {
        /// Correlation identity for the later action result.
        invocation_id: tau_proto::ActionInvocationId,
        /// Transcript that owns the action result.
        owner_agent_id: Option<tau_proto::AgentId>,
    },
    /// Directed response after committed history and context deliveries.
    LoadResult(tau_proto::LoadSessionAgentResult),
    /// Harness-owned prediction of this UI's current ordinary-quit outcome.
    UiQuitDispositionChanged {
        /// Current ordinary-quit outcome for this UI only.
        disposition: tau_proto::UiQuitDisposition,
        /// Startup barrier completed after this update reaches the input owner.
        initial_applied: Option<InitialQuitProjectionSender>,
    },
    /// One decoded harness delivery admitted to the bounded remote FIFO.
    Remote {
        /// Original decoded event allocation moved intact from
        /// `RendererDelivery` for renderer interpretation.
        event: Box<Event>,
        /// Original authenticated source, never inferred from payload fields.
        publisher: Option<tau_proto::EventPublisher>,
        /// Historical deliveries must never restore endpoint ownership.
        replay: bool,
        /// Presentation-only interpretation derived during cold-attach staging.
        presentation: cold_attach_stager::RendererPresentation,
        /// Presentation-only shell starts disproved by the attach snapshot.
        abandoned_shell_starts: Vec<cold_attach_stager::ShellStartPresentation>,
        /// Harness-provided observation time; folded progress uses the newest
        /// contributing statistics sample's time.
        recorded_at: UnixMicros,
        /// Process-local content-free stage correlation.
        delivery_id: RendererDeliveryId,
        /// Encoded frame bytes charged to the queue budget.
        queue_bytes: usize,
        /// Monotonic queue admission time.
        enqueued_at: Instant,
        /// Accounting receipts for original frames folded into this projection.
        folded_frames: Vec<RendererQueueFrame>,
    },
    ToolTimerTick,
    /// The harness disconnected after every earlier remote FIFO item.
    RemoteDisconnect {
        /// Optional harness-provided disconnect reason.
        reason: Option<String>,
        /// Process-local content-free stage correlation.
        delivery_id: RendererDeliveryId,
        /// Encoded frame bytes charged to the queue budget.
        queue_bytes: usize,
        /// Monotonic queue admission time.
        enqueued_at: Instant,
    },
}

/// Queue accounting retained for each frame absorbed into a folded projection.
struct RendererQueueFrame {
    /// Process-local content-free stage correlation.
    delivery_id: RendererDeliveryId,
    /// Encoded frame bytes charged to the queue budget.
    queue_bytes: usize,
    /// Monotonic queue admission time.
    enqueued_at: Instant,
}

struct TerminalInputLoopCtx {
    /// UI-local copy-on-edit transfers on this attachment.
    blob_edit: blob_edit::BlobEdit,
    /// UI-only catalog and verified downloads, bound to this attachment.
    clipboard_export: clipboard_export::ClipboardExport,
    /// UI-owned authenticated extension inventory and operation correlations.
    shell_client: Arc<Mutex<tau_shell_interaction::Client>>,
    /// Bounds reservations before staged create and fences dispatch on exit.
    shell_admission: Arc<ShellAdmission>,
    /// Upload control on this attachment's existing bidirectional transport.
    paste_upload: paste_upload::PasteUpload,
    /// Directed quit acknowledgments, consumed before explicit detach exits.
    quit_results: Arc<Mutex<mpsc::Receiver<tau_proto::UiQuitResult>>>,
    fast_service_tier_state: Arc<path_std_sync::atomic::AtomicBool>,
    current_role_state: Arc<Mutex<Option<String>>>,
    routing: InputRoutingState,
    roles_available: Arc<Mutex<Vec<String>>>,
    role_groups_available: Arc<Mutex<Vec<tau_proto::HarnessRoleGroup>>>,
    role_group_memory: Arc<Mutex<HashMap<String, String>>>,
    theme: tau_themes::Theme,
    dirs: tau_config::settings::TauDirs,
    /// Immutable leading symbols shared with the event renderer.
    markers: Arc<TranscriptMarkers>,
    agent_in_progress: Arc<path_std_sync::atomic::AtomicBool>,
    remote_disconnected: Arc<AtomicBool>,
    /// Exact-transport replay admission, separate from selected-agent intent.
    subscription_handoff: Arc<Mutex<SubscriptionHandoff>>,
    renderer_tx: LocalRendererSender,
    active_session_state: Arc<Mutex<tau_proto::SessionId>>,
    editor_context: Arc<Mutex<tau_cli_term::EditorContext>>,
    action_state: ActionCommandState,
    draft_handle: DraftHandle,
    prompt_history: PromptHistoryStore,
    custom_prompts: Arc<Mutex<Vec<tau_proto::HarnessCustomPrompt>>>,
    ui_io_meter: UiIoMeter,
    /// Socket used for requester-directed roster snapshots.
    harness_socket_path: std::path::PathBuf,
    /// Canonical cumulative costs projected by the event renderer.
    agent_estimated_api_costs: crate::estimated_cost::AgentCostProjection,
    /// Admitted harness revision used to avoid sending unsupported controls.
    harness_protocol_version: Option<tau_proto::ProtocolVersion>,
}

#[derive(Clone)]
pub(crate) struct InputRoutingState {
    current_agent_state: Arc<Mutex<SelectionIntent>>,
    known_agents: Arc<Mutex<Vec<String>>>,
    agent_navigation: Arc<Mutex<AgentNavigation>>,
    ephemeral_agents: Arc<Mutex<std::collections::HashSet<tau_proto::AgentId>>>,
}

impl InputRoutingState {
    pub(crate) fn new(
        current_agent_state: Arc<Mutex<SelectionIntent>>,
        known_agents: Arc<Mutex<Vec<String>>>,
        agent_navigation: Arc<Mutex<AgentNavigation>>,
        ephemeral_agents: Arc<Mutex<std::collections::HashSet<tau_proto::AgentId>>>,
    ) -> Self {
        Self {
            current_agent_state,
            known_agents,
            agent_navigation,
            ephemeral_agents,
        }
    }

    pub(crate) fn selected_agent_id(&self) -> Option<tau_proto::AgentId> {
        self.current_agent_state
            .lock()
            .ok()
            .and_then(|intent| intent.selected_agent_id().cloned())
    }

    /// Returns the existing agent targeted by side-channel input actions.
    fn selected_side_agent_id(&self) -> Option<tau_proto::AgentId> {
        self.selected_agent_id()
    }

    /// Advances the attachment-local semantic target and returns its epoch.
    pub(crate) fn set_target(&self, target: UiTarget) -> u64 {
        if let Ok(mut intent) = self.current_agent_state.lock() {
            return intent.set_target(target);
        }
        0
    }

    #[cfg(test)]
    /// Selects one optional agent through the same semantic target transition
    /// used by input tests.
    pub(crate) fn set_selected_agent(&self, agent_id: Option<tau_proto::AgentId>) -> u64 {
        self.set_target(agent_id.map_or(UiTarget::Overview, UiTarget::Viewing))
    }

    fn target(&self) -> UiTarget {
        self.current_agent_state
            .lock()
            .map(|intent| intent.target().clone())
            .unwrap_or(UiTarget::Overview)
    }

    fn target_description(&self) -> String {
        match self.target() {
            UiTarget::InitialOverview | UiTarget::Overview => "overview".to_owned(),
            UiTarget::Viewing(agent_id) => agent_id.to_string(),
            UiTarget::Creating => "new agent".to_owned(),
        }
    }

    fn stage_create(
        &self,
        request: tau_proto::UiCreateAgent,
        editor_revision: u64,
        shell: Option<ShellSubmission>,
    ) -> Result<(), &'static str> {
        let mut intent = self
            .current_agent_state
            .lock()
            .map_err(|_| "input routing unavailable")?;
        intent.stage_create(request, editor_revision, shell)
    }

    fn has_pending_create(&self) -> bool {
        self.current_agent_state
            .lock()
            .is_ok_and(|intent| intent.has_pending_create())
    }

    fn clear_staged_create(&self, request_id: &str) {
        if let Ok(mut intent) = self.current_agent_state.lock() {
            intent.clear_staged_create(request_id);
        }
    }

    fn known_agents(&self) -> Vec<String> {
        self.known_agents
            .lock()
            .map(|agents| agents.clone())
            .unwrap_or_default()
    }

    fn active_agents(&self) -> std::collections::HashSet<tau_proto::AgentId> {
        self.agent_navigation
            .lock()
            .map(|navigation| navigation.active_agents())
            .unwrap_or_default()
    }

    fn live_agents(&self) -> std::collections::HashSet<tau_proto::AgentId> {
        self.agent_navigation
            .lock()
            .map(|navigation| navigation.live_agents())
            .unwrap_or_default()
    }

    fn active_count(&self) -> usize {
        self.agent_navigation
            .lock()
            .map(|navigation| navigation.active_count())
            .unwrap_or_default()
    }

    fn agent_is_known(&self, agent_id: &str) -> bool {
        self.known_agents
            .lock()
            .map(|agents| agents.iter().any(|known| known == agent_id))
            .unwrap_or(false)
    }

    fn agent_is_active(&self, agent_id: &tau_proto::AgentId) -> bool {
        self.agent_navigation
            .lock()
            .map(|navigation| navigation.active_agents().contains(agent_id))
            .unwrap_or(false)
    }

    fn agent_is_ephemeral(&self, agent_id: &tau_proto::AgentId) -> bool {
        self.ephemeral_agents
            .lock()
            .map(|agents| agents.contains(agent_id))
            .unwrap_or(false)
    }

    fn known_agent_reference(&self, reference: &str) -> Result<tau_proto::AgentId, String> {
        let agent_id = tau_proto::AgentId::parse_reference(reference)
            .map_err(|error| format!("invalid agent id `{reference}`: {error}"))?;
        if !self.agent_is_known(agent_id.as_str()) {
            return Err(format!("unknown agent: {agent_id}"));
        }
        Ok(agent_id)
    }

    fn resolve_agent_command_target(
        &self,
        target: Option<&str>,
        fallback: Option<tau_proto::AgentId>,
    ) -> Result<Option<tau_proto::AgentId>, String> {
        target
            .map(str::trim)
            .filter(|target| !target.is_empty())
            .map(|target| self.known_agent_reference(target))
            .transpose()
            .map(|target| target.or(fallback))
    }

    fn agent_switch_target(
        &self,
        target: Option<&str>,
    ) -> Result<Option<tau_proto::AgentId>, String> {
        let Some(arg) = target.map(str::trim).filter(|arg| !arg.is_empty()) else {
            return Err(":agent switch <agent_id|none>".to_owned());
        };
        if arg == "none" {
            return Ok(None);
        }
        self.known_agent_reference(arg).map(Some)
    }

    fn next_agent_cycle_selection(&self, delta: isize) -> Option<tau_proto::AgentId> {
        let current = self.selected_agent_id();
        let known = self.known_agents();
        let active = self
            .agent_navigation
            .lock()
            .map(|navigation| navigation.active_agents())
            .unwrap_or_default();
        let next = next_agent_cycle_selection(
            current.as_ref().map(tau_proto::AgentId::as_str),
            &known,
            &active,
            delta,
        );
        active
            .into_iter()
            .find(|agent_id| next.as_deref() == Some(agent_id.as_str()))
    }

    fn role_cycling_enabled(&self) -> bool {
        role_cycling_enabled(&self.current_agent_state)
    }
}

fn handle_agent_suspend_command(
    routing: &InputRoutingState,
    target: Option<&str>,
    print_local: &impl Fn(&str),
) -> Option<tau_proto::AgentId> {
    let target = match routing.resolve_agent_command_target(target, routing.selected_agent_id()) {
        Ok(target) => target,
        Err(message) => {
            print_local(&message);
            return None;
        }
    };
    let Some(agent_id) = target else {
        print_local(":agent suspend <agent_id>");
        return None;
    };
    Some(agent_id)
}

fn handle_agent_resume_command(
    routing: &InputRoutingState,
    target: Option<&str>,
    print_local: &impl Fn(&str),
) -> Option<tau_proto::AgentId> {
    let fallback = routing
        .selected_agent_id()
        .filter(|agent_id| !routing.agent_is_active(agent_id));
    let target = match routing.resolve_agent_command_target(target, fallback) {
        Ok(target) => target,
        Err(message) => {
            print_local(&message);
            return None;
        }
    };
    let Some(agent_id) = target else {
        print_local(":agent resume <agent_id>");
        return None;
    };
    Some(agent_id)
}

/// Local UI output used by the input thread while it holds `&mut HighTerm`.
///
/// The input loop cannot borrow `HighTerm` for rendering while it is also
/// waiting on `get_next_event`, so this helper owns a cloned `TermHandle` and
/// keeps the local status/echo styling in one place.
struct LocalTerminalOutput {
    handle: tau_cli_term::TermHandle,
    theme: tau_themes::Theme,
    /// Leading symbols, shared with remote transcript output.
    markers: Arc<TranscriptMarkers>,
}

impl LocalTerminalOutput {
    fn new(
        handle: tau_cli_term::TermHandle,
        theme: tau_themes::Theme,
        markers: Arc<TranscriptMarkers>,
    ) -> Self {
        Self {
            handle,
            theme,
            markers,
        }
    }

    fn set_theme(&mut self, theme: tau_themes::Theme) {
        self.theme = theme;
    }

    fn command_feedback(&self, message: &str) {
        use tau_cli_term::resolve::themed_block;
        use tau_themes::names;

        self.handle.print_output(
            "system-info",
            themed_block(
                &self.theme,
                names::SYSTEM_INFO,
                format!("{}{message}", self.markers.notice),
            ),
        );
    }

    fn command_echo(&self, text: &str) {
        use tau_cli_term::resolve::themed_block;
        use tau_themes::names;

        self.handle.print_output(
            "user-command",
            themed_block(&self.theme, names::USER_PROMPT, text.to_owned()),
        );
    }
}

/// Result of trying to consume a submitted line as a local command.
///
/// `NotHandled` means the line should become a normal user prompt. `Continue`
/// means a command consumed the line and the loop should wait for more input.
/// `Exit` carries the daemon-disposition decision for UI quit, session quit,
/// and detach.
enum CommandOutcome {
    NotHandled,
    Continue,
    Exit(InputLoopExit),
}

/// Prepared dynamic action dispatch and matching renderer owner update.
struct DynamicActionInvocation {
    /// Event sent to the harness/extension action provider.
    event: Event,
    /// Renderer command that records the invocation-time viewed transcript.
    renderer_cmd: RendererCmd,
}

enum NewAliasCommandEffect<'a> {
    StartNewAgent { role: Option<&'a str> },
    Usage(&'static str),
}

trait RecordedLineHandlers {
    fn handle_known_command(&mut self, text: &str) -> Result<CommandOutcome, CliError>;
    fn handle_dynamic_action(&mut self, text: &str) -> CommandOutcome;
    fn submit_prompt(
        &mut self,
        text: &str,
        submission: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit>;
    fn command_feedback(&mut self, message: &str);
}

/// Side effects driven by submitted-line orchestration.
///
/// Implementations may use raw `routing_text` only for command/action ownership
/// and ephemeral-target routing classification. Presentation and persistence
/// owners may retain only `history_line`.
trait SubmittedLineHandlers: RecordedLineHandlers {
    fn submitted_terminal(&self) -> Option<&tau_cli_term::TermHandle>;
    fn restore_input_if_subscription_blocked(&mut self, _line: &str) -> bool {
        false
    }
    fn replace_last_submitted_prompt(&mut self, text: String);
    fn finalize_last_submitted_prompt_history(&mut self);
    fn record_prompt_line(&mut self, record: SubmittedLineRecord<'_>);
    fn is_known_command_or_action(&self, text: &str) -> bool;
    fn command_echo(&mut self, text: &str);
    fn submit_shell(&mut self, _line: &str) -> bool {
        false
    }
    fn submit_literal_prompt(
        &mut self,
        text: &str,
        submission: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit>;
}

/// Named text views passed to submitted history and editor recording.
struct SubmittedLineRecord<'a> {
    /// Safe text retained by history and editor presentation owners.
    history_line: &'a str,
    /// Raw text limited to ownership and ephemeral-target routing decisions.
    routing_text: &'a str,
}

impl SubmittedLineRecord<'_> {
    /// Writes the history projection to the editor context and, when enabled
    /// for this target, queues the same projection for disk persistence.
    fn retain(
        &self,
        history: Option<&PromptHistoryStore>,
        editor_context: &Mutex<tau_cli_term::EditorContext>,
    ) -> Option<PromptHistoryAdmission> {
        let admission = history.map(|store| store.append(self.history_line));
        if let Ok(mut context) = editor_context.lock() {
            context.previous_prompt = Some(self.history_line.to_owned());
        }
        admission
    }
}

/// Mutable state for one terminal input loop invocation.
///
/// Keeping the borrows and owned context together lets each command-family
/// helper stay small while still sharing the same writer, session id, draft
/// mailbox, and local output path as the old monolithic loop.
struct TerminalInputSession<'a> {
    term: &'a mut tau_cli_term::HighTerm,
    writer: &'a WriterHandle,
    session_id: &'a mut tau_proto::SessionId,
    ctx: TerminalInputLoopCtx,
    output: LocalTerminalOutput,
    pending_new_agent_options: PendingNewAgentOptions,
    /// Current line's wrapping process-local diagnostic identity.
    prompt_diagnostic_seq: Option<u64>,
}

/// One-shot options staged while the UI is in new-agent mode, as governed by
/// `SPEC-tau-cli-new-agent-staging`.
#[derive(Default)]
struct PendingNewAgentOptions {
    /// Optional role override for the next created agent.
    ///
    /// This is a latency bridge between `:new <role>` and the asynchronous
    /// `harness.role_selected` echo, not a second durable role authority.
    role: Option<String>,
    /// Optional model override for the next created agent.
    model: Option<tau_proto::ModelId>,
    /// Optional reasoning effort override for the next created agent.
    effort: Option<tau_proto::ReasoningIntent>,
    /// Whether the next created agent should be memory-only.
    ephemeral: bool,
}

impl PendingNewAgentOptions {
    fn stage_role(&mut self, role: impl Into<String>) {
        self.role = Some(role.into());
    }

    fn take_role(&mut self) -> Option<String> {
        self.role.take()
    }

    fn clear_role(&mut self) {
        self.role = None;
    }

    fn apply_model_selection(
        &mut self,
        session_id: &tau_proto::SessionId,
        selected_agent_id: Option<tau_proto::AgentId>,
        model: tau_proto::ModelId,
    ) -> Option<Event> {
        if let Some(target_agent_id) = selected_agent_id {
            Some(crate::ui_events::agent_model_select(
                session_id,
                Some(target_agent_id),
                model,
            ))
        } else {
            self.stage_model(model);
            None
        }
    }

    fn stage_model(&mut self, model: tau_proto::ModelId) {
        self.model = Some(model);
    }

    fn take_model(&mut self) -> Option<tau_proto::ModelId> {
        self.model.take()
    }

    fn set_effort(&mut self, effort: Option<tau_proto::ReasoningIntent>) {
        self.effort = effort;
    }

    fn take_effort(&mut self) -> Option<tau_proto::ReasoningIntent> {
        self.effort.take()
    }

    fn take_ephemeral(&mut self) -> bool {
        std::mem::take(&mut self.ephemeral)
    }

    fn set_ephemeral(&mut self, ephemeral: bool) {
        self.ephemeral = ephemeral;
    }

    fn ephemeral(&self) -> bool {
        self.ephemeral
    }

    fn clear(&mut self) {
        self.role = None;
        self.model = None;
        self.effort = None;
        self.ephemeral = false;
    }
}

fn new_alias_role(text: &str) -> Result<Option<&str>, &'static str> {
    let rest = text.strip_prefix(":new").unwrap_or("").trim();
    let mut parts = rest.split_whitespace();
    let role = parts.next();
    if parts.next().is_some() {
        return Err(":new [role]");
    }
    Ok(role)
}

fn new_alias_command_effect(text: &str) -> NewAliasCommandEffect<'_> {
    match new_alias_role(text) {
        Ok(role) => NewAliasCommandEffect::StartNewAgent { role },
        Err(usage) => NewAliasCommandEffect::Usage(usage),
    }
}

fn stage_role_selection_for_new_agent(
    pending: &mut PendingNewAgentOptions,
    has_selected_agent: bool,
    event: &Event,
) {
    if has_selected_agent {
        return;
    }
    if let Event::UiRoleSelect(select) = event {
        pending.stage_role(select.role.clone());
    }
}

fn take_new_agent_role(pending: &mut PendingNewAgentOptions, current_role: String) -> String {
    pending.take_role().unwrap_or(current_role)
}

fn tree_command_message(
    session_id: &tau_proto::SessionId,
    target_agent_id: Option<tau_proto::AgentId>,
    text: &str,
) -> Result<Option<HarnessInputMessage>, &'static str> {
    if text == ":tree" {
        return Ok(Some(crate::ui_events::tree_request_message(
            session_id,
            target_agent_id,
        )));
    }
    if let Some(arg) = text.strip_prefix(":tree ") {
        let target = crate::ui_commands::parse_tree_navigation_target(arg)
            .map_err(|()| TREE_NAVIGATION_USAGE)?;
        return Ok(Some(HarnessInputMessage::emit(
            crate::ui_events::navigate_tree(session_id, target_agent_id, target),
        )));
    }
    Ok(None)
}

fn handle_tree_command_text(
    session_id: &tau_proto::SessionId,
    target_agent_id: Option<tau_proto::AgentId>,
    text: &str,
    writer: &WriterHandle,
    mut show_error: impl FnMut(&str),
) -> bool {
    match tree_command_message(session_id, target_agent_id, text) {
        Ok(Some(message)) => {
            let _ = send_frame(writer, &message);
            true
        }
        Ok(None) => false,
        Err(message) => {
            show_error(message);
            true
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct AgentDisplayNameRequest {
    agent_id: tau_proto::AgentId,
    display_name: String,
}

impl AgentDisplayNameRequest {
    fn from_agent_command(rest: &str, routing: &InputRoutingState) -> Result<Self, String> {
        let usage = ":agent name <agent_id> <display_name>";
        let rest = rest
            .strip_prefix("name")
            .ok_or_else(|| usage.to_owned())?
            .trim();
        let (agent_id, display_name) = rest
            .split_once(char::is_whitespace)
            .ok_or_else(|| usage.to_owned())?;
        let agent_id = agent_id.trim();
        let display_name = display_name.trim();
        if agent_id.is_empty() || display_name.is_empty() {
            return Err(usage.to_owned());
        }
        Ok(Self {
            agent_id: routing.known_agent_reference(agent_id)?,
            display_name: display_name.to_owned(),
        })
    }

    fn event(&self, session_id: &tau_proto::SessionId) -> Event {
        crate::ui_events::set_agent_display_name(
            session_id,
            self.agent_id.clone(),
            self.display_name.clone(),
        )
    }
}

fn name_alias_request(
    text: &str,
    selected_agent_id: Option<tau_proto::AgentId>,
    agent_is_known: impl FnOnce(&str) -> bool,
) -> Result<AgentDisplayNameRequest, String> {
    let display_name = text.strip_prefix(":name").unwrap_or("").trim();
    if display_name.is_empty() {
        return Err(":name <display_name>".to_owned());
    }
    let Some(agent_id) = selected_agent_id else {
        return Err(
            ":name requires a selected agent; use :agent switch <agent_id> or :agent name <agent_id> <display_name>"
                .to_owned(),
        );
    };
    if !agent_is_known(&agent_id) {
        return Err(format!("unknown agent: {agent_id}"));
    }
    Ok(AgentDisplayNameRequest {
        agent_id,
        display_name: display_name.to_owned(),
    })
}

fn prompt_line_targets_ephemeral_agent_state(
    text: &str,
    selected_agent_is_ephemeral: bool,
    has_selected_agent: bool,
    pending_new_agent_ephemeral: bool,
    local_or_action: bool,
) -> bool {
    if text.starts_with('!') && selected_agent_is_ephemeral {
        return true;
    }
    if local_or_action {
        return false;
    }
    if has_selected_agent {
        return selected_agent_is_ephemeral;
    }
    pending_new_agent_ephemeral
}

fn apply_ephemeral_staging_command(
    text: &str,
    has_selected_agent: bool,
    pending: &mut PendingNewAgentOptions,
    mut command_feedback: impl FnMut(&str),
) -> bool {
    if text != ":ephemeral" && !text.starts_with(":ephemeral ") {
        return false;
    }
    let Some(rest) = text.strip_prefix(":ephemeral") else {
        return false;
    };
    let rest = rest.trim();
    if !rest.is_empty() && !matches!(rest, "on" | "off") || text.split_whitespace().count() > 2 {
        command_feedback(":ephemeral [on|off]");
        return true;
    }
    if has_selected_agent {
        command_feedback("Use :new first; :ephemeral controls only the next new agent.");
        return true;
    }
    match rest {
        "on" => pending.set_ephemeral(true),
        "off" => pending.set_ephemeral(false),
        "" => {
            let next = !pending.ephemeral();
            pending.set_ephemeral(next);
        }
        _ => unreachable!("validated above"),
    }
    if pending.ephemeral() {
        command_feedback("next agent will be ephemeral (forgotten when this daemon exits)");
    } else {
        command_feedback("next agent will be persistent");
    }
    true
}

fn apply_effort_staging_command(
    text: &str,
    is_creating_agent: bool,
    pending: &mut PendingNewAgentOptions,
    mut command_feedback: impl FnMut(&str),
) -> bool {
    let Some(result) = parse_effort_command(text) else {
        return false;
    };
    if !is_creating_agent {
        command_feedback("Use :new first; :effort controls only the next new agent.");
        return true;
    }
    match result {
        Ok(effort) => {
            pending.set_effort(effort);
            match effort {
                Some(effort) => {
                    command_feedback(&format!("next agent effort set to {effort}"));
                }
                None => command_feedback("next agent effort reset to its role default"),
            }
        }
        Err(error) => command_feedback(&error),
    }
    true
}

fn parse_effort_command(text: &str) -> Option<Result<Option<tau_proto::ReasoningIntent>, String>> {
    if text != ":effort" && !text.starts_with(":effort ") {
        return None;
    }
    let mut parts = text.split_whitespace();
    let _command = parts.next();
    let Some(value) = parts.next() else {
        return Some(Err(
            ":effort <provider_default|disabled|0.0..1.0|reset>".to_owned()
        ));
    };
    if parts.next().is_some() {
        return Some(Err(
            ":effort <provider_default|disabled|0.0..1.0|reset>".to_owned()
        ));
    }
    Some(crate::ui_commands::parse_effort_override(value))
}

impl<'a> TerminalInputSession<'a> {
    fn run(&mut self) -> Result<InputLoopExit, CliError> {
        loop {
            let event = self.term.get_next_event().map_err(|error| {
                if let Some(diagnostic) = tau_cli_term::foreground_restoration_diagnostic(&error) {
                    CliError::ForegroundOwnershipUnconfirmed {
                        message: error.to_string(),
                        diagnostic,
                    }
                } else if tau_cli_term::is_output_failure(&error) {
                    CliError::TerminalOutputFailed(error.to_string())
                } else {
                    CliError::Io(error)
                }
            })?;
            if let Ok(active_session) = self.ctx.active_session_state.lock()
                && self.session_id.as_str() != active_session.as_str()
            {
                self.session_id.clone_from(&active_session);
            }
            if let Some(exit) = self.handle_event(event)? {
                return Ok(exit);
            }
        }
    }

    fn handle_event(
        &mut self,
        event: tau_cli_term::Event,
    ) -> Result<Option<InputLoopExit>, CliError> {
        use tau_cli_term::Event as TermEvent;

        match event {
            TermEvent::PasteBlobsUpload { id, content } => {
                if !blob_rpc::supported(self.ctx.harness_protocol_version) {
                    self.term.handle().finish_paste_upload(
                        id,
                        Err(
                            "harness does not support UI uploads (requires protocol major 30)"
                                .to_owned(),
                        ),
                    );
                } else {
                    self.ctx.paste_upload.start_content(
                        self.session_id.clone(),
                        id,
                        content,
                        self.term.handle().clone(),
                    );
                }
                Ok(None)
            }
            TermEvent::PastePngUpload { id, bytes } => {
                if !blob_rpc::supported(self.ctx.harness_protocol_version) {
                    self.term.handle().finish_paste_upload(
                        id,
                        Err(
                            "harness does not support UI uploads (requires protocol major 30)"
                                .to_owned(),
                        ),
                    );
                } else {
                    self.ctx.paste_upload.start_content(
                        self.session_id.clone(),
                        id,
                        tau_cli_term::PasteContent::Png(bytes),
                        self.term.handle().clone(),
                    );
                }
                Ok(None)
            }
            TermEvent::PasteUpload { id, text } => {
                if !blob_rpc::supported(self.ctx.harness_protocol_version) {
                    self.term.handle().finish_paste_upload(
                        id,
                        Err(
                            "harness does not support UI uploads (requires protocol major 30)"
                                .to_owned(),
                        ),
                    );
                } else {
                    self.ctx.paste_upload.start(
                        self.session_id.clone(),
                        id,
                        text,
                        self.term.handle().clone(),
                    );
                }
                Ok(None)
            }
            TermEvent::PasteCancelled { id } => {
                self.ctx.paste_upload.cancel(id);
                Ok(None)
            }
            TermEvent::Line(line, submission) => self.handle_line(&line, submission),
            TermEvent::Eof => Ok(self.handle_eof()),
            TermEvent::CancelPrompt => {
                self.send_cancel_prompt();
                Ok(None)
            }
            other => {
                self.handle_non_exit_event(other)?;
                Ok(None)
            }
        }
    }

    fn handle_non_exit_event(&mut self, event: tau_cli_term::Event) -> Result<(), CliError> {
        use tau_cli_term::Event as TermEvent;

        // These events update local UI/session state only; none of them can
        // terminate the input loop, unlike submitted lines and EOF.

        match event {
            TermEvent::Resize { .. } => {
                tracing::debug!(target: "tau_cli::ui", "terminal resized");
            }
            TermEvent::FocusChanged { focused } => self.send_focus_changed(focused),
            TermEvent::BufferChanged => {
                self.update_draft();
            }
            TermEvent::Action(action) => self.handle_binding_action(&action)?,
            TermEvent::BackTab => self.handle_binding_action("cycle-role-group")?,
            TermEvent::Escape => {
                if let Some(message) = locked(&self.ctx.subscription_handoff).submission_blocked() {
                    self.output.command_feedback(message);
                } else {
                    self.recall_queued_prompt();
                }
            }
            TermEvent::Line(..)
            | TermEvent::Eof
            | TermEvent::CancelPrompt
            | TermEvent::PasteUpload { .. }
            | TermEvent::PastePngUpload { .. }
            | TermEvent::PasteBlobsUpload { .. }
            | TermEvent::PasteCancelled { .. } => {}
        }
        Ok(())
    }

    fn handle_binding_action(&mut self, action: &str) -> Result<(), CliError> {
        if action != "verbose-mode-toggle"
            && let Some(message) = locked(&self.ctx.subscription_handoff).submission_blocked()
        {
            self.output.command_feedback(message);
            return Ok(());
        }
        match action {
            "fast-toggle" => self.toggle_fast_service_tier(),
            "verbose-mode-toggle" => {
                let _ = self.ctx.renderer_tx.send(RendererCmd::ToggleVerboseMode);
            }
            "cycle-role" | "cycle-role-group" if self.retry_edit_prompt_completion() => {}
            "cycle-role" => self.cycle_role_inner(),
            "cycle-role-group" => self.cycle_role_group(),
            "agent-previous" => self.switch_agent_by_delta(-1),
            "agent-next" => self.switch_agent_by_delta(1),
            "agent-pick" => {
                return self.pick_agent(path_crate_list_agents::AgentPickerFilter::Active);
            }
            "agent-pick-all" => {
                return self.pick_agent(path_crate_list_agents::AgentPickerFilter::All);
            }
            "shell-prompt-edit-chat" => return self.edit_prompt_chat(),
            _ => self
                .output
                .command_feedback(&format!("binding: unknown application action `{action}`")),
        }
        Ok(())
    }

    /// Keeps Tab useful if a response preview has not populated the menu yet.
    fn retry_edit_prompt_completion(&self) -> bool {
        if !self.term.handle().prompt_completions_enabled() {
            return false;
        }
        let Some(agent_id) = self.selected_agent_id() else {
            return false;
        };
        if self.ctx.routing.agent_is_ephemeral(&agent_id) {
            return false;
        }
        let handle = self.term.handle();
        let buffer = handle.get_buffer();
        let before_cursor = buffer.get(..handle.get_cursor()).unwrap_or_default();
        if ![PROMPT_RESPOND, PROMPT_EXPORT_CLIPBOARD]
            .into_iter()
            .any(|path| {
                tau_cli_term::strip_command_path(before_cursor, path)
                    .is_some_and(|args| !args.is_empty())
            })
        {
            return false;
        }
        handle.request_completion_refresh_if_generation(handle.completion_refresh_generation());
        true
    }

    fn send_focus_changed(&self, focused: bool) {
        let _ = send_event(
            self.writer,
            &Event::UiFocusChanged(UiFocusChanged {
                session_id: self.session_id.clone(),
                focused,
            }),
        );
    }

    fn recall_queued_prompt(&self) {
        if self.ctx.harness_protocol_version < Some(tau_proto::ProtocolVersion::new(29, 65)) {
            self.output
                .command_feedback("Queued prompt recall requires protocol 29.65 or newer.");
            return;
        }
        let request =
            locked(&self.ctx.routing.current_agent_state).recall_request(self.session_id.clone());
        if let Some(request) = request {
            let _ = send_event(self.writer, &Event::UiRecallQueuedPrompt(request));
        }
    }

    /// Preserves the unsubmitted editor text and one-shot options on admission
    /// failure.
    fn restore_input_if_subscription_blocked(&mut self, text: &str) -> bool {
        let message = locked(&self.ctx.subscription_handoff)
            .submission_blocked()
            .map(str::to_owned);
        let Some(message) = message else {
            return false;
        };
        let restored = restore_submitted_input(self.term.handle(), text);
        self.output.command_feedback(&message);
        if restored {
            self.update_draft();
        }
        true
    }

    fn handle_line(
        &mut self,
        line: &str,
        submission: tau_cli_term::PromptSubmission,
    ) -> Result<Option<InputLoopExit>, CliError> {
        let started = Instant::now();
        let diagnostic_seq = NEXT_PROMPT_SUBMISSION_DIAGNOSTIC_SEQ.fetch_add(1, Ordering::Relaxed);
        self.prompt_diagnostic_seq = Some(diagnostic_seq);
        let result = handle_submitted_line_with_handlers(line, submission, self);
        self.prompt_diagnostic_seq = None;
        tracing::trace!(
            target: "tau_cli::prompt_submission",
            diagnostic_seq,
            stage = "chat_history_routing",
            prompt_bytes = line.len(),
            stage_us = started.elapsed().as_micros(),
            "content-free prompt submission stage"
        );
        result
    }

    fn handle_known_command(&mut self, text: &str) -> Result<CommandOutcome, CliError> {
        // Keep session-lifecycle commands first: UI/session quit and detach
        // exit immediately. A daemon never switches its bound session.
        let outcome = self.handle_session_command(text)?;
        if !matches!(outcome, CommandOutcome::NotHandled) {
            return Ok(outcome);
        }
        if let Some(command) = crate::binding_commands::parse(text) {
            match command {
                Ok(action) => self.handle_binding_action(action)?,
                Err(message) => self.output.command_feedback(message),
            }
            return Ok(CommandOutcome::Continue);
        }
        if let Some(args) = tau_cli_term::strip_command_path(text, PROMPT_RESPOND_HISTORY) {
            if args.trim().is_empty() {
                self.edit_prompt_chat()?;
            } else {
                self.output
                    .command_feedback("usage: :prompt respond-history");
            }
            return Ok(CommandOutcome::Continue);
        }
        if let Some(args) = tau_cli_term::strip_command_path(text, PROMPT_RESPOND) {
            if let Some(response) = self.resolve_prompt_response(PROMPT_RESPOND, args) {
                self.term
                    .edit_prompt_with_response(response)
                    .map_err(prompt_editor_error)?;
                self.update_draft();
            }
            return Ok(CommandOutcome::Continue);
        }
        if let Some(args) = tau_cli_term::strip_command_path(text, PROMPT_EXPORT_CLIPBOARD) {
            if let Some(response) = self.resolve_prompt_response(PROMPT_EXPORT_CLIPBOARD, args) {
                let seed = self.term.prompt_response_editor_seed(response);
                self.ctx
                    .clipboard_export
                    .copy_local_text(self.term.handle(), seed);
            }
            return Ok(CommandOutcome::Continue);
        }
        if let Some(args) = tau_cli_term::strip_command_path(text, BLOB_EDIT) {
            self.edit_blob(args)?;
            return Ok(CommandOutcome::Continue);
        }
        if self.handle_non_session_command(text) {
            return Ok(CommandOutcome::Continue);
        }
        Ok(CommandOutcome::NotHandled)
    }

    fn handle_non_session_command(&mut self, text: &str) -> bool {
        // The grouping mirrors the old dispatch order while keeping each
        // command-family helper below the cargo-crap hotspot range.
        self.handle_clipboard_export_command(text)
            || self.handle_custom_prompt_command(text)
            || self.handle_navigation_or_role_shortcut(text)
            || self.handle_utility_shortcut(text)
    }

    /// Keeps blob bytes outside prompt state and ordinary command feedback.
    fn edit_blob(&mut self, args: &str) -> Result<(), CliError> {
        if !blob_rpc::supported(self.ctx.harness_protocol_version) {
            self.output
                .command_feedback("Blob editing requires harness protocol major 30.");
            return Ok(());
        }
        let result = self
            .ctx
            .blob_edit
            .edit(args, |path| self.term.edit_file(path));
        match result {
            Ok(message) => self.output.command_feedback(&message),
            Err(error) => {
                if let Some(diagnostic) = error.foreground_restoration_diagnostic() {
                    return Err(CliError::ForegroundOwnershipUnconfirmed {
                        message: error.to_string(),
                        diagnostic,
                    });
                }
                self.output.command_feedback(&format!("Blob edit: {error}"));
            }
        }
        Ok(())
    }

    fn handle_clipboard_export_command(&mut self, text: &str) -> bool {
        let Some(args) = tau_cli_term::strip_command_path(text, BLOB_EXPORT_CLIPBOARD) else {
            return false;
        };
        if !blob_rpc::supported(self.ctx.harness_protocol_version) {
            self.output
                .command_feedback("Clipboard export requires harness protocol major 30.");
        } else if let Err(error) = self
            .ctx
            .clipboard_export
            .start(args, self.term.handle().clone())
        {
            self.output.command_feedback(error);
        }
        true
    }

    fn handle_custom_prompt_command(&mut self, text: &str) -> bool {
        let Some(result) = custom_prompt_replacement_from_snapshot(text, || {
            self.ctx
                .custom_prompts
                .lock()
                .map(|prompts| prompts.clone())
                .unwrap_or_default()
        }) else {
            return false;
        };
        match result {
            Ok(prompt) => {
                let cursor = prompt.len();
                self.term.handle().set_buffer(prompt, cursor);
                self.term.handle().redraw();
                self.update_draft();
            }
            Err(message) => self.output.command_feedback(&message),
        }
        true
    }

    fn handle_navigation_or_role_shortcut(&mut self, text: &str) -> bool {
        self.handle_tree_or_compact_command(text) || self.handle_role_setting_shortcut(text)
    }

    fn handle_utility_shortcut(&mut self, text: &str) -> bool {
        self.handle_effort_command(text)
            || self.handle_ephemeral_command(text)
            || self.handle_utility_command(text)
            || self.handle_role_selection_command(text)
    }

    fn handle_effort_command(&mut self, text: &str) -> bool {
        if parse_effort_command(text).is_none() {
            return false;
        }
        if let Some(error) = agent_effort_support_error(self.ctx.harness_protocol_version) {
            self.output.command_feedback(error);
            return true;
        }
        if let Some(agent_id) = self.selected_agent_id() {
            let result = parse_effort_command(text).expect("checked effort command");
            match result {
                Ok(effort) => {
                    let event = crate::ui_events::agent_effort_select(
                        self.session_id,
                        Some(agent_id),
                        effort,
                    );
                    let _ = send_event(self.writer, &event);
                }
                Err(error) => self.output.command_feedback(&error),
            }
            return true;
        }
        apply_effort_staging_command(
            text,
            matches!(self.ctx.routing.target(), UiTarget::Creating),
            &mut self.pending_new_agent_options,
            |message| self.output.command_feedback(message),
        )
    }

    fn handle_ephemeral_command(&mut self, text: &str) -> bool {
        apply_ephemeral_staging_command(
            text,
            self.selected_agent_id().is_some(),
            &mut self.pending_new_agent_options,
            |message| self.output.command_feedback(message),
        )
    }

    fn record_prompt_line_with_routing(&self, record: SubmittedLineRecord<'_>) {
        let started = Instant::now();
        let store = (!self.prompt_line_targets_ephemeral_agent(record.routing_text))
            .then_some(&self.ctx.prompt_history);
        let admission = record.retain(store, &self.ctx.editor_context);
        match admission {
            None | Some(PromptHistoryAdmission::Queued | PromptHistoryAdmission::IgnoredEmpty) => {}
            Some(PromptHistoryAdmission::DroppedFull) => {
                tracing::warn!(
                    target: "tau_cli::ui",
                    "dropped prompt history because the persistence queue is full"
                );
            }
            Some(PromptHistoryAdmission::DroppedUnavailable) => {
                tracing::warn!(
                    target: "tau_cli::ui",
                    "dropped prompt history because persistence is unavailable"
                );
            }
        }
        tracing::trace!(
            target: "tau_cli::prompt_submission",
            diagnostic_seq = self.prompt_diagnostic_seq,
            stage = "chat_history",
            history_admission = admission.map_or("ephemeral", PromptHistoryAdmission::diagnostic_class),
            stage_us = started.elapsed().as_micros(),
            "content-free prompt-history stage"
        );
    }

    fn prompt_line_targets_ephemeral_agent(&self, text: &str) -> bool {
        let selected_agent_id = self.selected_agent_id();
        let selected_agent_is_ephemeral = selected_agent_id
            .as_ref()
            .is_some_and(|agent_id| self.ctx.routing.agent_is_ephemeral(agent_id));
        prompt_line_targets_ephemeral_agent_state(
            text,
            selected_agent_is_ephemeral,
            selected_agent_id.is_some(),
            self.pending_new_agent_options.ephemeral(),
            is_known_static_command(text) || self.ctx.action_state.is_known_action_line(text),
        )
    }

    fn handle_session_command(&mut self, text: &str) -> Result<CommandOutcome, CliError> {
        let exit = interactive_exit::InteractiveExit {
            prepare: &|| self.pause_shell_for_exit(),
            resume: &|| {
                self.term.cancel_prepared_exit()?;
                self.ctx.shell_admission.set_paused(false);
                Ok(())
            },
            shutdown: &|| send_ui_shutdown_request(self.writer),
            detach: &|| request_ui_quit(self.writer, &locked(&self.ctx.quit_results), true),
            disconnected: &|| self.ctx.remote_disconnected.load(Ordering::Acquire),
            feedback: &|message| {
                self.output.command_feedback(message);
                self.term.handle().redraw_sync();
            },
            deferred: self.term.handoff_request_is_deferred(),
        }
        .execute(text)?;
        if !matches!(exit, CommandOutcome::NotHandled) {
            return Ok(exit);
        }
        if text == ":cancel" {
            self.send_cancel_prompt();
            return Ok(CommandOutcome::Continue);
        }
        if text == ":retry" {
            let _ = send_event(
                self.writer,
                &crate::ui_events::retry_prompt(self.session_id, self.selected_side_agent_id()),
            );
            return Ok(CommandOutcome::Continue);
        }
        if handle_extension_command_text(
            text,
            self.writer,
            self.ctx.harness_protocol_version,
            |message| self.output.command_feedback(message),
        ) {
            return Ok(CommandOutcome::Continue);
        }
        if text
            .strip_prefix(":retry")
            .is_some_and(|suffix| suffix.chars().next().is_some_and(char::is_whitespace))
        {
            self.output.command_feedback("usage: :retry");
            return Ok(CommandOutcome::Continue);
        }
        if text == ":session" || text.starts_with(":session ") {
            self.handle_session_namespace(text)?;
            return Ok(CommandOutcome::Continue);
        }

        Ok(CommandOutcome::NotHandled)
    }

    fn handle_session_namespace(&mut self, text: &str) -> Result<(), CliError> {
        let rest = text.strip_prefix(":session").unwrap_or("").trim();
        let mut parts = rest.split_whitespace();
        let subcommand = parts.next();
        let extra = parts.next();
        match (subcommand, extra) {
            (Some("new"), None) => {
                self.output.command_feedback(
                    "start another Tau invocation in a new terminal to create another session",
                );
                Ok(())
            }
            (None, None) => {
                self.output.command_feedback(
                    "session switching is unavailable; start another Tau invocation in a new terminal",
                );
                Ok(())
            }
            _ => {
                self.output.command_feedback(
                    "session switching is unavailable; start another Tau invocation in a new terminal",
                );
                Ok(())
            }
        }
    }

    fn send_cancel_prompt(&self) {
        let target_agent_id = self.selected_side_agent_id();
        let _ = self.ctx.renderer_tx.send(RendererCmd::CancelShell {
            agent_id: target_agent_id.clone(),
        });
        tracing::info!(
            target: "tau_cli::frontend_progress",
            target_agent_id = target_agent_id.as_ref().map(ToString::to_string),
            "cancel input received and target resolved"
        );
        let _ = send_cancel_prompt_frame(self.writer, self.session_id, target_agent_id);
        tracing::trace!(
            target: "tau_cli::frontend_progress",
            "cancel uplink finished"
        );
    }

    fn selected_side_agent_id(&self) -> Option<tau_proto::AgentId> {
        self.ctx.routing.selected_side_agent_id()
    }

    fn handle_tree_or_compact_command(&self, text: &str) -> bool {
        self.handle_tree_command(text) || self.handle_compact_command(text)
    }

    fn handle_tree_command(&self, text: &str) -> bool {
        handle_tree_command_text(
            self.session_id,
            self.selected_side_agent_id(),
            text,
            self.writer,
            |message| self.output.command_feedback(message),
        )
    }

    fn handle_compact_command(&self, text: &str) -> bool {
        if text == ":compact" {
            let _ = send_event(
                self.writer,
                &crate::ui_events::compact_request(self.session_id, self.selected_side_agent_id()),
            );
            return true;
        }
        if text.starts_with(":compact ") {
            self.output
                .command_feedback(":compact forces a compaction pass and takes no arguments");
            return true;
        }
        false
    }

    fn handle_role_setting_shortcut(&self, text: &str) -> bool {
        self.handle_fast_shortcut(text)
    }

    fn handle_fast_shortcut(&self, text: &str) -> bool {
        if text == ":fast" {
            self.toggle_fast_service_tier();
            return true;
        }
        if text.starts_with(":fast ") {
            self.output.command_feedback(":fast toggles Fast mode");
            return true;
        }
        false
    }

    fn handle_utility_command(&mut self, text: &str) -> bool {
        if self.handle_session_stats_command(text) {
            return true;
        }
        if handle_debug_command_text(text, &self.ctx.ui_io_meter, self.writer, |message| {
            self.output.command_feedback(message);
        }) {
            return true;
        }
        if self.handle_version_command(text) {
            return true;
        }
        if self.handle_provider_command(text) || self.handle_provider_auth_command(text) {
            return true;
        }
        self.handle_utility_alias_command(text)
    }

    /// Handles the local session-wide token totals command.
    fn handle_session_stats_command(&self, text: &str) -> bool {
        if text == ":session-stats" {
            let _ = self.ctx.renderer_tx.send(RendererCmd::ShowSessionStats);
            return true;
        }
        if text.starts_with(":session-stats ") {
            self.output
                .command_feedback(":session-stats takes no arguments");
            return true;
        }
        false
    }

    /// Handles the no-argument local version command and invalid variants.
    fn handle_version_command(&self, text: &str) -> bool {
        if text == ":version" {
            self.output.command_feedback(&crate::version_label());
            return true;
        }
        if text.starts_with(":version ") {
            self.output.command_feedback(":version takes no arguments");
            return true;
        }
        false
    }

    /// Handles the local provider command and its usage feedback.
    fn handle_provider_command(&self, text: &str) -> bool {
        if tau_cli_term::strip_command_path(text, PROVIDER_USAGE)
            .is_some_and(|args| args.trim().is_empty())
        {
            let _ = self.ctx.renderer_tx.send(RendererCmd::ShowProviderUsage);
            return true;
        }
        if tau_cli_term::strip_command_path(text, PROVIDER_COMMAND).is_some() {
            self.output.command_feedback("usage: :provider usage");
            return true;
        }
        false
    }

    /// Handles provider authentication before the generic command aliases.
    fn handle_provider_auth_command(&self, text: &str) -> bool {
        if let Some(provider) = text.strip_prefix(":provider-auth ") {
            let provider = provider.trim();
            if !provider.is_empty() {
                let output = &self.output;
                run_provider_auth(
                    provider,
                    &|message| output.command_feedback(message),
                    |args| {
                        self.term
                            .run_with_external_terminal(|| {
                                tau_ext_provider_builtin::run_provider_cli(args)
                                    .map_err(|error| error.to_string())
                            })
                            .map_err(|error| format!("terminal handoff failed: {error}"))?
                    },
                );
            }
            return true;
        }
        if text == ":provider-auth" {
            let output = &self.output;
            run_provider_auth("", &|message| output.command_feedback(message), |args| {
                self.term
                    .run_with_external_terminal(|| {
                        tau_ext_provider_builtin::run_provider_cli(args)
                            .map_err(|error| error.to_string())
                    })
                    .map_err(|error| format!("terminal handoff failed: {error}"))?
            });
            return true;
        }
        false
    }

    /// Routes command aliases that mutate this terminal input session.
    fn handle_utility_alias_command(&mut self, text: &str) -> bool {
        if text == ":theme" || text.starts_with(":theme ") {
            self.handle_theme_command(text);
            return true;
        }
        if text == ":agent" || text.starts_with(":agent ") {
            self.handle_agent_command(text);
            return true;
        }
        if text == ":new" || text.starts_with(":new ") {
            self.handle_new_alias(text);
            return true;
        }
        if text == ":name" || text.starts_with(":name ") {
            self.handle_name_alias(text);
            return true;
        }
        if text == ":suspend" || text.starts_with(":suspend ") {
            self.handle_suspend_alias(text);
            return true;
        }
        if text == ":resume" || text.starts_with(":resume ") {
            self.handle_resume_alias(text);
            return true;
        }
        if text == ":set" || text.starts_with(":set ") {
            let output = &self.output;
            handle_set_command(
                text,
                self.term.handle(),
                &self.ctx.renderer_tx,
                &|message| output.command_feedback(message),
            );
            return true;
        }

        false
    }

    fn handle_theme_command(&mut self, text: &str) {
        let name = text.strip_prefix(":theme").unwrap_or("").trim();
        if name.is_empty() {
            let names = crate::theme::available_theme_choices(&self.ctx.dirs)
                .into_iter()
                .map(path_crate_theme::ThemeChoice::into_listing_text)
                .collect::<Vec<_>>()
                .join(", ");
            self.output
                .command_feedback(&format!(":theme <name>; available: {names}"));
            return;
        }
        let theme = match crate::theme::select_theme_for_command(&self.ctx.dirs, name) {
            Ok(theme) => theme,
            Err(error) => {
                self.output.command_feedback(&format!(":theme: {error}"));
                return;
            }
        };
        self.ctx.theme = theme.clone();
        self.term.set_theme(theme.clone());
        self.output.set_theme(theme.clone());
        let current_role = self
            .ctx
            .current_role_state
            .lock()
            .ok()
            .and_then(|role| role.clone());
        self.ctx
            .markers
            .apply_prompt(self.term.handle(), &theme, current_role.as_deref());
        let _ = self.ctx.renderer_tx.send(RendererCmd::SetTheme {
            theme: theme.clone(),
        });
        self.output
            .command_feedback(&format!("theme set to `{name}` for this UI"));
    }

    fn handle_agent_command(&mut self, text: &str) {
        match agent_command_effect(text, &self.ctx.routing) {
            Ok(AgentCommandEffect::ShowStatus) => {
                let current = self.ctx.routing.target_description();
                let known_agents = self.ctx.routing.known_agents();
                let active_count = self.ctx.routing.active_count();
                self.output.command_feedback(&format!(
                    ":agent <new|switch|load|suspend|resume|auto|name> [agent_id]; current: {current}; active: {active_count}; known: {}",
                    known_agents.join(", ")
                ));
            }
            Ok(AgentCommandEffect::Load(agent_id)) => {
                if self.ctx.harness_protocol_version < Some(tau_proto::ProtocolVersion::new(29, 64))
                {
                    self.output
                        .command_feedback("agent load requires protocol 29.64 or newer");
                    return;
                }
                let request = tau_proto::LoadSessionAgent {
                    request_id: crate::ui_client::next_request_id("agent-load"),
                    session_id: self.session_id.clone(),
                    agent_id,
                };
                if let Err(e) =
                    send_frame(self.writer, &HarnessInputMessage::LoadSessionAgent(request))
                {
                    self.output
                        .command_feedback(&format!("agent load send failed; outcome unknown: {e}"));
                }
            }
            Ok(AgentCommandEffect::New) => self.handle_agent_new(None),
            Ok(AgentCommandEffect::Switch(target)) => self.apply_agent_switch(target),
            Ok(AgentCommandEffect::SetNavigation { agent_id, action }) => {
                self.send_agent_navigation_mode_request(agent_id, action);
            }
            Ok(AgentCommandEffect::SetDisplayName(request)) => {
                self.send_agent_display_name_request(request);
            }
            Err(message) => self.output.command_feedback(&message),
        }
    }

    fn handle_name_alias(&self, text: &str) {
        match name_alias_request(text, self.selected_agent_id(), |agent_id| {
            self.agent_is_known(agent_id)
        }) {
            Ok(request) => self.send_agent_display_name_request(request),
            Err(message) => self.output.command_feedback(&message),
        }
    }

    fn send_agent_display_name_request(&self, request: AgentDisplayNameRequest) {
        let event = request.event(self.session_id);
        if send_event(self.writer, &event).is_ok() {
            self.output.command_feedback(&format!(
                "requested agent {} display name set to: {}",
                request.agent_id.as_str(),
                request.display_name
            ));
        }
    }

    fn handle_new_alias(&mut self, text: &str) {
        match new_alias_command_effect(text) {
            NewAliasCommandEffect::StartNewAgent { role } => self.handle_agent_new(role),
            NewAliasCommandEffect::Usage(usage) => self.output.command_feedback(usage),
        }
    }

    fn handle_suspend_alias(&self, text: &str) {
        if text.trim() != ":suspend" {
            self.output.command_feedback(":suspend");
            return;
        }
        self.handle_agent_suspend(None);
    }

    fn handle_resume_alias(&self, text: &str) {
        if text.trim() != ":resume" {
            self.output.command_feedback(":resume");
            return;
        }
        self.handle_agent_resume(None);
    }

    fn selected_agent_id(&self) -> Option<tau_proto::AgentId> {
        self.ctx.routing.selected_agent_id()
    }

    /// Loads the selected durable conversation and opens the existing external
    /// prompt editor with its exact Markdown projection below the marker.
    fn edit_prompt_chat(&mut self) -> Result<(), CliError> {
        let Some(chat) = self.load_selected_history(tau_session_inspect::load_agent_chat) else {
            return Ok(());
        };
        self.term
            .edit_prompt_with_chat(chat.to_markdown())
            .map_err(prompt_editor_error)?;
        self.update_draft();
        Ok(())
    }

    /// Resolves the same durable response for the editor and clipboard.
    fn resolve_prompt_response(&self, command: &str, argument: &str) -> Option<String> {
        let Some(selector) = ResponseSelector::parse(argument.trim()) else {
            self.output
                .command_feedback(&format!("usage: {command} [response_rel_idx|agent_id/seq]"));
            return None;
        };
        let replies = self.load_selected_history(tau_session_inspect::load_agent_responses)?;
        match selector.resolve(&replies) {
            Ok(response) => Some(response.to_owned()),
            Err(error) => {
                self.output.command_feedback(&format!("{command}: {error}"));
                None
            }
        }
    }

    /// Loads the current durable journal without substituting retained UI
    /// fragments when no exact full-history source exists.
    fn load_selected_history<T>(
        &self,
        load: impl FnOnce(&Path, &tau_proto::AgentId) -> Result<T, tau_session_inspect::InspectError>,
    ) -> Option<T> {
        let Some(agent_id) = self.selected_agent_id() else {
            self.output
                .command_feedback("select an agent before using conversation history");
            return None;
        };
        if self.ctx.routing.agent_is_ephemeral(&agent_id) {
            self.output.command_feedback(
                "durable conversation history is unavailable for memory-only agents; ordinary C-o prompt editing remains available",
            );
            return None;
        }
        let agents_dir = conversation_agents_dir(&self.ctx.dirs);
        match load(&agents_dir, &agent_id) {
            Ok(history) => Some(history),
            Err(error) => {
                self.output
                    .command_feedback(&format!("could not load conversation history: {error}"));
                None
            }
        }
    }

    fn handle_agent_new(&mut self, role: Option<&str>) {
        if let Some(role) = role {
            self.pending_new_agent_options.stage_role(role);
            let _ = send_event(
                self.writer,
                &Event::UiRoleSelect(tau_proto::UiRoleSelect {
                    role: role.to_owned(),
                }),
            );
        } else {
            self.pending_new_agent_options.clear_role();
        }
        self.set_empty_target(EmptyUiTarget::Creating);
    }

    fn set_empty_target(&mut self, target: EmptyUiTarget) {
        let intent_epoch = self.ctx.routing.set_target(target.into());
        self.dismiss_completion_menu();
        self.retarget_current_draft();
        let _ = self.ctx.renderer_tx.send(RendererCmd::SetEmptyTarget {
            intent_epoch,
            target,
        });
    }

    fn apply_agent_switch(&mut self, target: Option<tau_proto::AgentId>) {
        match target {
            None => {
                let intent_epoch = self.ctx.routing.set_target(UiTarget::Overview);
                let _ = self.ctx.renderer_tx.send(RendererCmd::SetEmptyTarget {
                    intent_epoch,
                    target: EmptyUiTarget::Overview,
                });
                self.dismiss_completion_menu();
                self.retarget_current_draft();
            }
            Some(agent_id) => {
                let intent_epoch = self
                    .ctx
                    .routing
                    .set_target(UiTarget::Viewing(agent_id.clone()));
                let _ = self.ctx.renderer_tx.send(RendererCmd::SwitchAgent {
                    agent_id,
                    intent_epoch,
                });
                self.pending_new_agent_options.clear();
                self.dismiss_completion_menu();
                self.retarget_current_draft();
            }
        }
    }

    fn handle_agent_suspend(&self, target: Option<&str>) {
        if let Some(agent_id) =
            handle_agent_suspend_command(&self.ctx.routing, target, &|message| {
                self.output.command_feedback(message);
            })
        {
            self.send_agent_navigation_mode_request(
                agent_id,
                tau_proto::UiAgentNavigationModeAction::SetSuspended,
            );
        }
    }

    fn handle_agent_resume(&self, target: Option<&str>) {
        if let Some(agent_id) = handle_agent_resume_command(&self.ctx.routing, target, &|message| {
            self.output.command_feedback(message);
        }) {
            self.send_agent_navigation_mode_request(
                agent_id,
                tau_proto::UiAgentNavigationModeAction::SetActive,
            );
        }
    }

    fn send_agent_navigation_mode_request(
        &self,
        agent_id: tau_proto::AgentId,
        action: tau_proto::UiAgentNavigationModeAction,
    ) {
        let event = crate::ui_events::set_agent_navigation_mode(self.session_id, agent_id, action);
        let _ = send_event(self.writer, &event);
    }

    fn agent_is_known(&self, agent_id: &str) -> bool {
        self.ctx.routing.agent_is_known(agent_id)
    }

    fn handle_role_selection_command(&mut self, text: &str) -> bool {
        if text == ":role" || text.starts_with(":role ") {
            self.handle_role_command(text);
            return true;
        }
        if let Some(model) = text.strip_prefix(":model ") {
            let model = model.trim();
            if !model.is_empty() {
                match model.parse::<tau_proto::ModelId>() {
                    Ok(model) => {
                        if let Some(event) = self.pending_new_agent_options.apply_model_selection(
                            self.session_id,
                            self.ctx.routing.selected_side_agent_id(),
                            model.clone(),
                        ) {
                            let _ = send_event(self.writer, &event);
                        } else {
                            self.output
                                .command_feedback(&format!("next agent model set to {model}"));
                        }
                    }
                    Err(error) => self.output.command_feedback(&error.to_string()),
                }
            }
            return true;
        }
        if text == ":model" {
            // No argument — just a reminder.
            return true;
        }

        false
    }

    fn handle_role_command(&mut self, text: &str) {
        let rest = text.strip_prefix(":role").unwrap_or("").trim();
        match crate::ui_commands::parse_role_command(rest) {
            Ok(Some(event)) => {
                let has_selected_agent = self.selected_agent_id().is_some();
                stage_role_selection_for_new_agent(
                    &mut self.pending_new_agent_options,
                    has_selected_agent,
                    &event,
                );
                let _ = send_event(self.writer, &event);
            }
            Ok(None) => self.output.command_feedback(
                ":role <role> [delete|model|effort|verbosity|thinking-summary|service-tier|compaction-threshold|tools|enable-tool-groups|disable-tool-groups|enable-tools|disable-tools] [value]",
            ),
            Err(error) => self.output.command_feedback(&error),
        }
    }

    fn handle_dynamic_action(&self, text: &str) -> CommandOutcome {
        let invocation = match prepare_dynamic_action_invocation(
            &self.ctx.action_state,
            &self.ctx.routing,
            self.session_id,
            text,
        ) {
            Ok(Some(invocation)) => invocation,
            Ok(None) => return CommandOutcome::NotHandled,
            Err(error) => {
                self.output.command_feedback(&error);
                return CommandOutcome::Continue;
            }
        };
        self.invalidate_pending_draft();
        // Record the renderer owner before sending `action.invoke`: fast
        // completions carry only `invocation_id`, so result/error routing must
        // already know which transcript was viewed at invocation time.
        let _ = self.ctx.renderer_tx.send(invocation.renderer_cmd);
        if send_event(self.writer, &invocation.event).is_err() {
            CommandOutcome::Exit(InputLoopExit::Quit)
        } else {
            CommandOutcome::Continue
        }
    }

    fn handle_shell_shortcut(&mut self, text: &str) {
        let target = self.ctx.routing.target();
        let command = self
            .ctx
            .shell_client
            .lock()
            .expect(MUTEX_POISONED)
            .prepare_execution(text);
        let command = match command {
            Ok(command) => command,
            Err(error) => {
                self.output.command_feedback(&error);
                return;
            }
        };
        let staged = command.includes_agent_context() && target == UiTarget::Creating;
        let agent_id = match target {
            UiTarget::Viewing(id) => Some(id),
            _ => None,
        };
        if command.includes_agent_context() && !staged && agent_id.is_none() {
            self.output.command_feedback(
                "!! requires a selected loaded agent; use !instance command for UI-only output",
            );
            return;
        }
        let submission = match self.ctx.shell_admission.reserve(command) {
            Ok(submission) => submission,
            Err(error) => {
                if restore_submitted_input(self.term.handle(), text) {
                    self.update_draft();
                }
                self.output.command_feedback(error);
                return;
            }
        };
        if staged {
            self.send_staged_shell_create(text, submission);
        } else if self
            .ctx
            .renderer_tx
            .send(RendererCmd::SubmitShell {
                submission,
                agent_id,
            })
            .is_err()
        {
            self.output
                .command_feedback("shell command was not sent: attachment disconnected");
        }
    }

    /// Keep the reserved shell slot with its original staged create request.
    fn send_staged_shell_create(&mut self, text: &str, submission: ShellSubmission) {
        match self.stage_first_submission(text, Some(submission), PromptCommandHandling::Interpret)
        {
            Ok(Some(request)) => {
                self.invalidate_pending_draft();
                let request_id = request.request_id.clone();
                if let Err(error) = send_event(self.writer, &Event::UiCreateAgent(request)) {
                    self.ctx.routing.clear_staged_create(&request_id);
                    self.output.command_feedback(&format!(
                        "Agent creation outcome unconfirmed: {error}; shell command was not sent."
                    ));
                }
            }
            Ok(None) => (),
            Err(error) => self.output.command_feedback(error),
        }
    }

    /// Consume one-shot creation options only after a valid first input is
    /// ready.
    fn stage_first_submission(
        &mut self,
        text: &str,
        shell: Option<ShellSubmission>,
        command_handling: PromptCommandHandling,
    ) -> Result<Option<tau_proto::UiCreateAgent>, &'static str> {
        let is_prompt = shell.is_none();
        route_create_submission(&self.ctx.routing, self.term.handle(), text, shell, || {
            let current_role = self
                .ctx
                .current_role_state
                .lock()
                .ok()
                .and_then(|role| role.clone())
                .unwrap_or_else(|| DEFAULT_AGENT_ROLE.to_owned());
            let role = take_new_agent_role(&mut self.pending_new_agent_options, current_role);
            crate::ui_prompt::create_user_agent(
                self.session_id,
                role,
                is_prompt.then(|| text.to_owned()),
                CreateUserAgentPromptOptions {
                    model_override: self.pending_new_agent_options.take_model(),
                    effort_override: self.pending_new_agent_options.take_effort(),
                    ephemeral: self.pending_new_agent_options.take_ephemeral(),
                    command_handling,
                },
            )
        })
    }

    fn submit_prompt(
        &mut self,
        text: &str,
        submission: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit> {
        self.submit_prompt_with_command_handling(text, PromptCommandHandling::Interpret, submission)
    }

    fn submit_literal_prompt(
        &mut self,
        text: &str,
        submission: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit> {
        self.submit_prompt_with_command_handling(
            text,
            PromptCommandHandling::LiteralEscape,
            submission,
        )
    }

    fn submit_prompt_with_command_handling(
        &mut self,
        text: &str,
        command_handling: PromptCommandHandling,
        submission: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit> {
        if self.restore_input_if_subscription_blocked(text) {
            return None;
        }
        let target = self.ctx.routing.target();
        if text.is_empty() && matches!(target, UiTarget::InitialOverview | UiTarget::Overview) {
            return None;
        }
        let event = match route_prompt_submission(
            &self.ctx.routing,
            target,
            self.term.handle(),
            self.session_id,
            text,
            command_handling,
            submission,
        ) {
            Ok(Some(prompt)) => Event::UiPromptSubmitted(prompt),
            Ok(None) => match self.stage_first_submission(text, None, command_handling) {
                Ok(Some(request)) => Event::UiCreateAgent(request),
                Ok(None) => return None,
                Err(message) => {
                    self.output.command_feedback(message);
                    self.update_draft();
                    return None;
                }
            },
            Err(message) => {
                self.output.command_feedback(&message);
                self.update_draft();
                return None;
            }
        };
        self.invalidate_pending_draft();
        self.ctx
            .agent_in_progress
            .store(true, path_std_sync_atomic::Ordering::Relaxed);
        let frame_started = Instant::now();
        let event_kind = event.name();
        let create_request_id = match &event {
            Event::UiCreateAgent(request) => Some(request.request_id.clone()),
            _ => None,
        };
        let message = durable_emit_message_owned(event);
        tracing::trace!(
            target: "tau_cli::prompt_submission",
            diagnostic_seq = self.prompt_diagnostic_seq,
            stage = "frame_construct",
            event_kind = %event_kind,
            stage_us = frame_started.elapsed().as_micros(),
            "content-free prompt frame construction stage"
        );
        if send_frame_with_diagnostic(self.writer, &message, self.prompt_diagnostic_seq).is_err() {
            if let Some(request_id) = create_request_id.as_deref() {
                self.ctx.routing.clear_staged_create(request_id);
            }
            return Some(InputLoopExit::Quit);
        }

        None
    }

    fn invalidate_pending_draft(&self) {
        // Submission terminates the in-flight draft window — the buffer just
        // got cleared by the user pressing Enter, so any pending draft is now
        // stale. Invalidate before sending the submission/action so a debounce
        // thread that already took an older snapshot can't emit it afterward.
        invalidate_pending_draft(&self.ctx.draft_handle);
    }

    fn handle_eof(&self) -> Option<InputLoopExit> {
        if !self.ctx.remote_disconnected.load(Ordering::Acquire)
            && self
                .ctx
                .agent_in_progress
                .load(path_std_sync_atomic::Ordering::Relaxed)
        {
            self.output.command_feedback(EOF_DURING_AGENT_NOTICE);
            return None;
        }

        if !self.ctx.remote_disconnected.load(Ordering::Acquire)
            && !self.term.input_shutdown_requested()
            && !self.prepare_interactive_exit()
        {
            return None;
        }
        Some(InputLoopExit::Quit)
    }

    /// Cancels user-selected lifecycle operations before any daemon side effect
    /// when terminal input ownership cannot be safely released.
    fn prepare_interactive_exit(&self) -> bool {
        interactive_exit::prepare(&|| self.pause_shell_for_exit(), &|message| {
            self.output.command_feedback(message)
        })
    }

    fn pause_shell_for_exit(&self) -> io::Result<()> {
        self.term.prepare_interactive_exit()?;
        self.ctx.shell_admission.set_paused(true);
        Ok(())
    }

    fn update_draft(&self) {
        handle_prompt_buffer_changed(
            self.term.handle(),
            &self.ctx.routing,
            self.ctx.draft_handle.as_ref(),
            self.session_id.clone(),
        );
    }

    fn retarget_current_draft(&self) {
        let mut intent = locked(&self.ctx.routing.current_agent_state);
        let draft = self.term.handle().draft_snapshot();
        intent.record_editable_draft(&draft.0);
        let target_agent_id = intent.selected_agent_id().cloned();
        retarget_prompt_draft_snapshot(
            self.ctx.draft_handle.as_ref(),
            self.session_id.clone(),
            target_agent_id,
            draft,
        );
        tracing::trace!(target: "tau_cli::ui", "prompt draft target changed");
    }

    fn toggle_fast_service_tier(&self) {
        // `fast_service_tier_state` is kept in sync by renderer events.
        // Toggling from Fast sends `None` to restore the role/model
        // default; toggling from any other state requests explicit Fast
        // service.
        let enabled = self
            .ctx
            .fast_service_tier_state
            .load(path_std_sync_atomic::Ordering::Relaxed);
        let service_tier = if enabled {
            None
        } else {
            Some(tau_proto::ServiceTier::Fast)
        };
        self.send_current_role_update(tau_proto::UiRoleUpdateAction::SetServiceTier {
            service_tier,
        });
    }

    fn send_current_role_update(&self, action: tau_proto::UiRoleUpdateAction) {
        let output = &self.output;
        send_current_role_update(
            self.writer,
            &self.ctx.current_role_state,
            action,
            &|message| output.command_feedback(message),
        );
    }

    fn switch_agent_by_delta(&mut self, delta: isize) {
        match dispatch_agent_cycle(&self.ctx.routing, &self.ctx.renderer_tx, delta) {
            AgentCycleAction::KeepSelection => {}
            AgentCycleAction::Select(_) => {
                self.pending_new_agent_options.clear();
                self.dismiss_completion_menu();
                self.retarget_current_draft();
            }
        }
    }

    fn pick_agent(
        &mut self,
        filter: crate::list_agents::AgentPickerFilter,
    ) -> Result<(), CliError> {
        let session_id = self.session_id.clone();
        let costs = self.ctx.agent_estimated_api_costs.snapshot();
        let resolution = with_agent_roster(
            || {
                crate::list_agents::request_at_socket(
                    &self.ctx.harness_socket_path,
                    &session_id,
                    tau_proto::SessionAgentListScope::Current,
                )
            },
            |agents| {
                resolve_agent_picker(
                    agents,
                    filter,
                    |agent_id| costs.get(agent_id).copied(),
                    |rows| self.term.pick_agent_row_with_fzf(rows),
                    || {
                        crate::list_agents::request_at_socket(
                            &self.ctx.harness_socket_path,
                            &session_id,
                            tau_proto::SessionAgentListScope::Current,
                        )
                        .ok()
                    },
                    || self.session_id == &session_id,
                    |agent_id| self.ctx.routing.agent_is_known(agent_id),
                )
            },
        );
        match resolution {
            AgentPickerResolution::NoChange => {}
            AgentPickerResolution::Notice(message) => {
                self.output
                    .command_feedback(&format!("agent-picker: {message}"));
            }
            AgentPickerResolution::Fatal {
                message,
                diagnostic,
            } => {
                return Err(CliError::ForegroundOwnershipUnconfirmed {
                    message,
                    diagnostic,
                });
            }
            AgentPickerResolution::Select(agent_id) => {
                if self.selected_agent_id().as_ref() != Some(&agent_id) {
                    self.switch_to_agent(agent_id);
                }
            }
        }
        Ok(())
    }

    fn switch_to_agent(&mut self, agent_id: tau_proto::AgentId) {
        self.pending_new_agent_options.clear();
        let intent_epoch = self
            .ctx
            .routing
            .set_target(UiTarget::Viewing(agent_id.clone()));
        self.dismiss_completion_menu();
        self.retarget_current_draft();
        let _ = self.ctx.renderer_tx.send(RendererCmd::SwitchAgent {
            agent_id,
            intent_epoch,
        });
    }

    fn dismiss_completion_menu(&mut self) {
        if self.term.dismiss_completion_menu() {
            self.update_draft();
        }
    }

    fn cycle_role_group(&mut self) {
        if self.agent_is_selected() {
            return;
        }
        let output = &self.output;
        let groups = self
            .ctx
            .role_groups_available
            .lock()
            .map(|groups| groups.clone())
            .unwrap_or_default();
        let selected = if groups.is_empty() {
            cycle_role(
                self.writer,
                &self.ctx.current_role_state,
                &self.ctx.roles_available,
                &|message| output.command_feedback(message),
            )
        } else {
            cycle_role_in_groups(
                self.writer,
                &self.ctx.current_role_state,
                &self.ctx.role_group_memory,
                &groups,
                false,
                &|message| output.command_feedback(message),
            )
        };
        if let Some(role) = selected {
            self.pending_new_agent_options.stage_role(role);
        }
    }

    fn agent_is_selected(&self) -> bool {
        !self.ctx.routing.role_cycling_enabled()
    }

    fn cycle_role_inner(&mut self) {
        if self.agent_is_selected() {
            return;
        }
        let output = &self.output;
        let groups = self
            .ctx
            .role_groups_available
            .lock()
            .map(|groups| groups.clone())
            .unwrap_or_default();
        if groups.is_empty() {
            return;
        }
        if let Some(role) = cycle_role_in_groups(
            self.writer,
            &self.ctx.current_role_state,
            &self.ctx.role_group_memory,
            &groups,
            true,
            &|message| output.command_feedback(message),
        ) {
            self.pending_new_agent_options.stage_role(role);
        }
    }
}

/// Record editor changes without disturbing terminal-owned completion previews
/// or dismissal. Remote replies use generation-checked refreshes separately.
fn handle_prompt_buffer_changed(
    handle: &tau_cli_term::TermHandle,
    routing: &InputRoutingState,
    draft_handle: &(Mutex<DraftSlot>, Condvar),
    session_id: SessionId,
) {
    // Serialize capture through enqueue with renderer-side recall. Otherwise
    // a pre-recall BufferChanged could publish stale text in the new epoch.
    let mut intent = locked(&routing.current_agent_state);
    let draft = handle.draft_snapshot();
    intent.record_editable_draft(&draft.0);
    queue_prompt_draft_snapshot(
        draft_handle,
        session_id,
        intent.selected_agent_id().cloned(),
        draft,
    );
    tracing::trace!(target: "tau_cli::ui", "prompt draft updated");
}

#[derive(Debug, Eq, PartialEq)]
enum AgentCommandEffect {
    ShowStatus,
    New,
    Switch(Option<tau_proto::AgentId>),
    Load(tau_proto::AgentId),
    SetNavigation {
        agent_id: tau_proto::AgentId,
        action: tau_proto::UiAgentNavigationModeAction,
    },
    SetDisplayName(AgentDisplayNameRequest),
}

fn agent_command_effect(
    text: &str,
    routing: &InputRoutingState,
) -> Result<AgentCommandEffect, String> {
    let rest = text.strip_prefix(":agent").unwrap_or("").trim();
    if rest.is_empty() {
        return Ok(AgentCommandEffect::ShowStatus);
    }
    if rest
        .strip_prefix("name")
        .is_some_and(|suffix| suffix.chars().next().is_none_or(char::is_whitespace))
    {
        return AgentDisplayNameRequest::from_agent_command(rest, routing)
            .map(AgentCommandEffect::SetDisplayName);
    }

    let mut parts = rest.split_whitespace();
    let Some(subcommand) = parts.next() else {
        return Ok(AgentCommandEffect::ShowStatus);
    };
    let target = parts.next();
    if parts.next().is_some() {
        return Err(
            ":agent: too many arguments (use :agent <new|switch|load|suspend|resume|auto|name> [agent_id])"
                .to_owned(),
        );
    }
    match subcommand {
        "new" => target
            .is_none()
            .then_some(AgentCommandEffect::New)
            .ok_or_else(|| ":agent new".to_owned()),
        "load" => target
            .ok_or_else(|| ":agent load <agent_id>".to_owned())
            .and_then(|id|tau_proto::AgentId::parse_reference(id).map_err(|error|format!("invalid agent id `{id}`: {error}")))
            .map(AgentCommandEffect::Load),
        "switch" => routing
            .agent_switch_target(target)
            .map(AgentCommandEffect::Switch),
        "suspend" => agent_navigation_command_effect(
            routing,
            target,
            routing.selected_agent_id(),
            tau_proto::UiAgentNavigationModeAction::SetSuspended,
            ":agent suspend <agent_id>",
        ),
        "resume" => agent_navigation_command_effect(
            routing,
            target,
            routing
                .selected_agent_id()
                .filter(|agent_id| !routing.agent_is_active(agent_id)),
            tau_proto::UiAgentNavigationModeAction::SetActive,
            ":agent resume <agent_id>",
        ),
        "auto" => agent_navigation_command_effect(
            routing,
            target,
            routing.selected_agent_id(),
            tau_proto::UiAgentNavigationModeAction::SetActiveAuto,
            ":agent auto <agent_id>",
        ),
        _ => Err(
            ":agent <new|switch|load|suspend|resume|auto|name> [agent_id]; use :agent switch <agent_id>"
                .to_owned(),
        ),
    }
}

fn agent_navigation_command_effect(
    routing: &InputRoutingState,
    target: Option<&str>,
    fallback: Option<tau_proto::AgentId>,
    action: tau_proto::UiAgentNavigationModeAction,
    usage: &str,
) -> Result<AgentCommandEffect, String> {
    let agent_id = routing
        .resolve_agent_command_target(target, fallback)?
        .ok_or_else(|| usage.to_owned())?;
    Ok(AgentCommandEffect::SetNavigation { agent_id, action })
}

/// Terminal-local outcome from one complete agent picker interaction.
#[derive(Debug, Eq, PartialEq)]
enum AgentPickerResolution {
    /// Preserve selection and draft without a notice.
    NoChange,
    /// Preserve selection and draft while showing this notice.
    Notice(String),
    /// Exit the attachment because foreground ownership remains unconfirmed.
    Fatal {
        /// Complete user-facing failure message.
        message: String,
        /// Bounded private restoration diagnostic.
        diagnostic: tau_cli_term::ForegroundRestorationDiagnostic,
    },
    /// Switch to this freshly revalidated agent.
    Select(tau_proto::AgentId),
}

/// Requests the current roster before allowing picker projection or execution.
fn with_agent_roster<E: std::fmt::Display>(
    request: impl FnOnce() -> Result<Vec<tau_proto::SessionAgentListEntry>, E>,
    continue_with: impl FnOnce(Vec<tau_proto::SessionAgentListEntry>) -> AgentPickerResolution,
) -> AgentPickerResolution {
    match request() {
        Ok(agents) => continue_with(agents),
        Err(error) => AgentPickerResolution::Notice(error.to_string()),
    }
}

/// Runs picker projection, selection, and fresh-snapshot revalidation.
fn resolve_agent_picker(
    agents: Vec<tau_proto::SessionAgentListEntry>,
    filter: crate::list_agents::AgentPickerFilter,
    cost_for_agent: impl Fn(&tau_proto::AgentId) -> Option<crate::estimated_cost::AgentCostSnapshot>,
    pick: impl FnOnce(&str) -> Result<Option<String>, tau_cli_term::ExternalProgramError>,
    refresh: impl FnOnce() -> Option<Vec<tau_proto::SessionAgentListEntry>>,
    session_is_current: impl FnOnce() -> bool,
    agent_is_known: impl FnOnce(&str) -> bool,
) -> AgentPickerResolution {
    let visible = crate::list_agents::picker_agents(agents, filter);
    let rows = crate::list_agents::format_picker_rows(&visible, cost_for_agent);
    let selected = match pick(&rows) {
        Ok(Some(row)) => row,
        Ok(None) => return AgentPickerResolution::NoChange,
        Err(error) if error.is_foreground_ownership_unconfirmed() => {
            return AgentPickerResolution::Fatal {
                message: error.to_string(),
                diagnostic: error
                    .foreground_restoration_diagnostic()
                    .expect("foreground fail-stop must retain a diagnostic"),
            };
        }
        Err(error) => return AgentPickerResolution::Notice(error.to_string()),
    };
    let agent_id = match crate::list_agents::selected_agent_id(&selected) {
        Ok(agent_id) => agent_id,
        Err(error) => return AgentPickerResolution::Notice(error),
    };
    let revalidated = refresh().is_some_and(|agents| {
        crate::list_agents::picker_selection_is_current(&agents, &agent_id, filter)
    });
    if !session_is_current() || !revalidated || !agent_is_known(agent_id.as_str()) {
        return AgentPickerResolution::Notice("selected agent is no longer available".to_owned());
    }
    AgentPickerResolution::Select(agent_id)
}

impl RecordedLineHandlers for TerminalInputSession<'_> {
    fn handle_known_command(&mut self, text: &str) -> Result<CommandOutcome, CliError> {
        TerminalInputSession::handle_known_command(self, text)
    }

    fn handle_dynamic_action(&mut self, text: &str) -> CommandOutcome {
        TerminalInputSession::handle_dynamic_action(self, text)
    }

    fn submit_prompt(
        &mut self,
        text: &str,
        submission: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit> {
        TerminalInputSession::submit_prompt(self, text, submission)
    }

    fn command_feedback(&mut self, message: &str) {
        self.output.command_feedback(message);
    }
}

impl SubmittedLineHandlers for TerminalInputSession<'_> {
    fn submitted_terminal(&self) -> Option<&tau_cli_term::TermHandle> {
        Some(self.term.handle())
    }

    fn restore_input_if_subscription_blocked(&mut self, line: &str) -> bool {
        TerminalInputSession::restore_input_if_subscription_blocked(self, line)
    }

    fn replace_last_submitted_prompt(&mut self, text: String) {
        self.term.replace_last_submitted_prompt(text);
    }

    fn finalize_last_submitted_prompt_history(&mut self) {
        self.term.finalize_last_submitted_prompt_history();
    }

    fn record_prompt_line(&mut self, record: SubmittedLineRecord<'_>) {
        self.record_prompt_line_with_routing(record);
    }

    fn is_known_command_or_action(&self, text: &str) -> bool {
        is_known_static_command(text) || self.ctx.action_state.is_known_action_line(text)
    }

    fn command_echo(&mut self, text: &str) {
        self.output.command_echo(text);
    }

    fn submit_shell(&mut self, line: &str) -> bool {
        self.handle_shell_shortcut(line);
        true
    }

    fn submit_literal_prompt(
        &mut self,
        text: &str,
        submission: tau_cli_term::PromptSubmission,
    ) -> Option<InputLoopExit> {
        TerminalInputSession::submit_literal_prompt(self, text, submission)
    }
}

pub(crate) fn role_cycling_enabled(current_agent_state: &Arc<Mutex<SelectionIntent>>) -> bool {
    current_agent_state
        .lock()
        .is_ok_and(|intent| intent.is_creating())
}

pub(crate) fn next_agent_cycle_selection(
    current: Option<&str>,
    known_agents: &[String],
    active_agent_ids: &std::collections::HashSet<tau_proto::AgentId>,
    delta: isize,
) -> Option<String> {
    let active_agents = known_agents
        .iter()
        .filter(|agent| active_agent_ids.contains(agent.as_str()))
        .collect::<Vec<_>>();
    let cycle_len = active_agents.len() as isize;
    if cycle_len == 0 {
        return None;
    }
    let current_index = current
        .and_then(|current| {
            active_agents
                .iter()
                .position(|agent| agent.as_str() == current)
        })
        .map_or(if delta < 0 { 0 } else { -1 }, |index| index as isize);
    let next_index = (current_index + delta).rem_euclid(cycle_len) as usize;
    Some(active_agents[next_index].to_string())
}

/// Input-loop action required to move from one selection to the next cycle
/// selection.
#[derive(Debug, Eq, PartialEq)]
enum AgentCycleAction {
    /// Keep the current input target unchanged.
    KeepSelection,
    /// Select the named active agent.
    Select(tau_proto::AgentId),
}

/// Translate a computed cycle selection into the input-loop operation that
/// publishes the corresponding renderer command.
fn agent_cycle_action(
    current: Option<&tau_proto::AgentId>,
    next: Option<tau_proto::AgentId>,
) -> AgentCycleAction {
    if current == next.as_ref() {
        AgentCycleAction::KeepSelection
    } else if let Some(next) = next {
        AgentCycleAction::Select(next)
    } else {
        AgentCycleAction::KeepSelection
    }
}

/// Update the input target and publish the renderer half of one previous/next
/// navigation action.
fn dispatch_agent_cycle(
    routing: &InputRoutingState,
    renderer_tx: &LocalRendererSender,
    delta: isize,
) -> AgentCycleAction {
    let current = routing.selected_agent_id();
    let next = routing.next_agent_cycle_selection(delta);
    let action = agent_cycle_action(current.as_ref(), next);
    match &action {
        AgentCycleAction::KeepSelection => {}
        AgentCycleAction::Select(agent_id) => {
            let intent_epoch = routing.set_target(UiTarget::Viewing(agent_id.clone()));
            let _ = renderer_tx.send(RendererCmd::SwitchAgent {
                agent_id: agent_id.clone(),
                intent_epoch,
            });
        }
    }
    action
}

fn prepare_dynamic_action_invocation(
    action_state: &ActionCommandState,
    routing: &InputRoutingState,
    session_id: &tau_proto::SessionId,
    text: &str,
) -> Result<Option<DynamicActionInvocation>, String> {
    let Some(dispatch) = action_state.parse_line(text) else {
        return Ok(None);
    };
    let dispatch = dispatch.map_err(|error| {
        redact_sensitive_action_line(text).map_or_else(
            || error.to_string(),
            |safe| format!("invalid arguments: {safe}"),
        )
    })?;
    let parsed = dispatch.parsed;
    // The daemon rejects reuse even after completion, across all UI
    // connections.
    let invocation_id =
        tau_proto::ActionInvocationId::parse(format!("action-{:032x}", rand::random::<u128>()))
            .expect("Tau-generated action invocation id must be valid");
    let owner_agent_id = routing.selected_agent_id();
    let event = Event::ActionInvoke(tau_proto::ActionInvoke {
        invocation_id: invocation_id.clone(),
        session_id: session_id.clone(),
        extension_name: dispatch.extension_name,
        instance_id: dispatch.instance_id,
        action_id: parsed.action_id.clone(),
        raw_line: text.to_owned(),
        argv: parsed.argv.clone(),
        arguments: parsed_action_arguments(&parsed.named_args),
    });
    let renderer_cmd = RendererCmd::ActionInvoked {
        invocation_id,
        owner_agent_id,
    };
    Ok(Some(DynamicActionInvocation {
        event,
        renderer_cmd,
    }))
}

fn terminal_input_loop(
    term: &mut tau_cli_term::HighTerm,
    writer: &WriterHandle,
    session_id: &mut tau_proto::SessionId,
    ctx: TerminalInputLoopCtx,
) -> Result<InputLoopExit, CliError> {
    // Cloned `TermHandle` so we can `print_output` for client-side
    // validation errors (`:role engineer effort foo`, `:tree blah`) from this
    // thread without borrowing `term` while the loop also holds
    // `&mut term` for `get_next_event`.
    let output = LocalTerminalOutput::new(
        term.handle().clone(),
        ctx.theme.clone(),
        ctx.markers.clone(),
    );
    term.handle().enable_paste_uploads(8192);
    TerminalInputSession {
        term,
        writer,
        session_id,
        ctx,
        output,
        pending_new_agent_options: PendingNewAgentOptions::default(),
        prompt_diagnostic_seq: None,
    }
    .run()
}

/// Drain definitively failed submissions until one starts or the queue stalls.
fn advance_interactive_shell(
    renderer: &mut EventRenderer,
    admission: &ShellAdmission,
    client: &Mutex<tau_shell_interaction::Client>,
    writer: &WriterHandle,
    output: &LocalTerminalOutput,
) {
    let Some(guard) = admission.dispatch_guard() else {
        return;
    };
    loop {
        let next = renderer.start_next_interactive_shell(&mut client.lock().expect(MUTEX_POISONED));
        match next {
            None => break,
            Some(Err(error)) => output.command_feedback(&error),
            Some(Ok(request)) => {
                if let Err(error) =
                    send_frame(writer, &tau_shell_interaction::request_message(&request))
                {
                    // A partially written request may have been delivered. Keep
                    // the slot until a terminal or disconnect; never resend it.
                    output.command_feedback(&format!(
                        "shell command outcome unconfirmed: {error}; execution was not retried"
                    ));
                }
                break;
            }
        }
    }
    drop(guard);
    renderer.show_interactive_shell_queue();
}

/// Cancel pending commands locally and send active cancellation after execute.
fn cancel_interactive_shell(
    renderer: &mut EventRenderer,
    client: &Mutex<tau_shell_interaction::Client>,
    writer: &WriterHandle,
    output: &LocalTerminalOutput,
    agent_id: Option<&tau_proto::AgentId>,
) {
    let cancelled = renderer.cancel_waiting_interactive_shell(agent_id);
    if cancelled != 0 {
        output.command_feedback(&format!("{cancelled} queued shell command(s) cancelled"));
    }
    let requests = client.lock().expect(MUTEX_POISONED).cancel(agent_id);
    for request in requests {
        if let Err(error) = send_frame(writer, &tau_shell_interaction::request_message(&request)) {
            output.command_feedback(&format!("shell cancellation unconfirmed: {error}"));
        }
    }
}

/// Returns the exact post-clear revision paired with the submitted line,
/// falling back only for non-raw test callers that have no line capture.
fn submitted_editor_revision(handle: &tau_cli_term::TermHandle) -> u64 {
    handle
        .last_submitted_buffer_revision()
        .unwrap_or_else(|| handle.get_buffer_revision())
}

/// Returns a locally refused line to the draft that owned the submission.
fn restore_submitted_input(handle: &tau_cli_term::TermHandle, text: &str) -> bool {
    handle.restore_submitted_buffer(submitted_editor_revision(handle), text.to_owned())
}

/// Resolve one prompt against the current input target. Only creation mode
/// delegates to staged creation; overview and stale views retain the draft.
fn route_prompt_submission(
    routing: &InputRoutingState,
    target: UiTarget,
    handle: &tau_cli_term::TermHandle,
    session_id: &tau_proto::SessionId,
    text: &str,
    command_handling: PromptCommandHandling,
    submission: tau_cli_term::PromptSubmission,
) -> Result<Option<UiPromptSubmitted>, String> {
    let target_agent_id = match target {
        UiTarget::Creating => return Ok(None),
        UiTarget::InitialOverview | UiTarget::Overview => {
            restore_submitted_input(handle, text);
            return Err("Select an existing agent or use :agent new.".into());
        }
        UiTarget::Viewing(id) => id,
    };
    if !locked(&routing.agent_navigation).is_live(&target_agent_id) {
        restore_submitted_input(handle, text);
        return Err(format!(
            "Agent {target_agent_id} is unavailable. For a completed delegate, use :agent load {target_agent_id}, then submit again."
        ));
    }
    Ok(Some(UiPromptSubmitted {
        response_schema: None,
        delivery_delay: Some(match submission {
            tau_cli_term::PromptSubmission::Queue => tau_proto::UiPromptDelivery::Policy(
                tau_proto::UiPromptActivationPolicy::WhenQuiescent,
            ),
            tau_cli_term::PromptSubmission::Submit => {
                tau_proto::UiPromptDelivery::Delay(Duration::ZERO)
            }
        }),
        literal: matches!(command_handling, PromptCommandHandling::LiteralEscape),
        session_id: session_id.clone(),
        text: text.to_owned(),
        agent_id: target_agent_id,
        message_class: tau_proto::PromptMessageClass::User,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
    }))
}

/// Stages one explicit create submission using the raw terminal's exact
/// post-submit revision, restoring the submitted text when creation is already
/// pending or staging fails. Empty submission has no existing target to flush
/// and returns no request, without consuming staged creation options.
fn route_create_submission(
    routing: &InputRoutingState,
    handle: &tau_cli_term::TermHandle,
    text: &str,
    shell: Option<ShellSubmission>,
    make_request: impl FnOnce() -> tau_proto::UiCreateAgent,
) -> Result<Option<tau_proto::UiCreateAgent>, &'static str> {
    if text.is_empty() {
        return Ok(None);
    }
    if routing.has_pending_create() {
        restore_submitted_input(handle, text);
        return Err("Agent creation is already pending.");
    }
    let request = make_request();
    let editor_revision = submitted_editor_revision(handle);
    if let Err(message) = routing.stage_create(request.clone(), editor_revision, shell) {
        restore_submitted_input(handle, text);
        return Err(message);
    }
    Ok(Some(request))
}

const AGENT_SUBCOMMAND_COMPLETIONS: &[(&str, &str)] = &[
    ("new", "Enter explicit new-agent creation mode"),
    ("switch", "Show a known agent transcript"),
    ("load", "Restore a completed delegate from session history"),
    ("suspend", "Exclude an active agent from navigation"),
    ("resume", "Make a loaded agent always navigation-eligible"),
    ("auto", "Make a loaded agent eligible only while running"),
    ("name", "Set an agent display name"),
];

fn build_agent_arg_completer(
    routing: InputRoutingState,
    agent_display_names: Arc<Mutex<HashMap<tau_proto::AgentId, String>>>,
    agent_completion_statuses: Arc<Mutex<HashMap<tau_proto::AgentId, String>>>,
) -> tau_cli_term::ArgCompleter {
    use tau_cli_term::CompletionItem;

    Arc::new(move |args: &[&str]| match args.len() {
        0 | 1 => {
            let needle = args.first().copied().unwrap_or("").to_lowercase();
            AGENT_SUBCOMMAND_COMPLETIONS
                .iter()
                .filter(|(subcommand, _)| completion_matches(subcommand, &needle))
                .map(|(subcommand, description)| CompletionItem::new(*subcommand, *description))
                .collect()
        }
        2 => {
            let known = routing.known_agents();
            let display_names = agent_display_names
                .lock()
                .map(|names| names.clone())
                .unwrap_or_default();
            let statuses = agent_completion_statuses
                .lock()
                .map(|statuses| statuses.clone())
                .unwrap_or_default();
            let active = routing.active_agents();
            let live = routing.live_agents();
            let raw_needle = args[1].to_lowercase();
            let (needle, prefixed) = match raw_needle.strip_prefix('@') {
                Some(needle) => (needle, true),
                None => (raw_needle.as_str(), false),
            };
            agent_completion_candidates(args[0], known, live, active)
                .into_iter()
                .filter(|agent| !prefixed || agent != "none")
                .filter(|agent| completion_matches(agent, needle))
                .map(|agent| {
                    let name = display_names
                        .get(agent.as_str())
                        .cloned()
                        .unwrap_or_else(|| agent.clone());
                    let description = if agent == "none" {
                        name
                    } else {
                        let status = statuses
                            .get(agent.as_str())
                            .map(String::as_str)
                            .unwrap_or("❓💤");
                        format!("{status} {name}")
                    };
                    CompletionItem::new(agent, description)
                })
                .collect()
        }
        _ => Vec::new(),
    })
}

fn build_agent_mention_completer(routing: InputRoutingState) -> tau_cli_term::ArgCompleter {
    use tau_cli_term::CompletionItem;

    Arc::new(move |args: &[&str]| {
        if args.len() != 1 {
            return Vec::new();
        }
        let known = routing.known_agents();
        let active = routing.active_agents();
        let needle = args[0].to_lowercase();
        known
            .into_iter()
            .filter(|agent| active.contains(agent.as_str()))
            .filter(|agent| completion_matches(agent, &needle))
            .map(|agent| CompletionItem::new(agent, "agent"))
            .collect()
    })
}

fn completion_matches(candidate: &str, needle: &str) -> bool {
    let lower = candidate.to_lowercase();
    needle.is_empty() || lower.starts_with(needle) || lower.contains(needle)
}

fn agent_completion_candidates(
    subcommand: &str,
    known_agents: Vec<String>,
    live_agents: std::collections::HashSet<tau_proto::AgentId>,
    active_agents: std::collections::HashSet<tau_proto::AgentId>,
) -> Vec<String> {
    match subcommand {
        "switch" => {
            let mut agents: Vec<String> = known_agents
                .into_iter()
                .filter(|agent| active_agents.contains(agent.as_str()))
                .collect();
            agents.insert(0, "none".to_owned());
            agents
        }
        "load" => known_agents
            .into_iter()
            .filter(|agent| !live_agents.contains(agent.as_str()))
            .collect(),
        "suspend" => known_agents
            .into_iter()
            .filter(|agent| active_agents.contains(agent.as_str()))
            .collect(),
        "resume" => known_agents
            .into_iter()
            .filter(|agent| {
                live_agents.contains(agent.as_str()) && !active_agents.contains(agent.as_str())
            })
            .collect(),
        "auto" => known_agents
            .into_iter()
            .filter(|agent| live_agents.contains(agent.as_str()))
            .collect(),
        "name" => known_agents,
        _ => Vec::new(),
    }
}

/// Build the `:theme` argument completer from built-in and user theme names.
fn build_theme_arg_completer(dirs: tau_config::settings::TauDirs) -> tau_cli_term::ArgCompleter {
    use tau_cli_term::CompletionItem;

    Arc::new(move |args: &[&str]| {
        if args.len() != 1 {
            return Vec::new();
        }
        let needle = args[0].to_lowercase();
        let mut prefix_matches = Vec::new();
        let mut substr_matches = Vec::new();
        for choice in crate::theme::available_theme_choices(&dirs) {
            let lower = choice.name.to_lowercase();
            let item = CompletionItem::new(choice.name, choice.description);
            if needle.is_empty() || lower.starts_with(&needle) {
                prefix_matches.push(item);
            } else if lower.contains(&needle) {
                substr_matches.push(item);
            }
        }
        prefix_matches.extend(substr_matches);
        prefix_matches
    })
}

/// Build the `:set` argument completer. The first arg is a setting
/// name (description = current value); the second arg is one of that
/// setting's allowed values (description = value meaning). Returns
/// no candidates from the third arg onward.
fn build_set_arg_completer(
    cli_state: Arc<Mutex<tau_config::settings::CliState>>,
) -> tau_cli_term::ArgCompleter {
    use tau_cli_term::CompletionItem;

    use crate::settings_registry;

    Arc::new(move |args: &[&str]| match args.len() {
        1 => {
            // Snapshot the current state once so every name's
            // description sees a consistent view.
            let snapshot = cli_state.lock().ok().map(|g| g.clone());
            let needle = args[0].to_lowercase();
            let mut prefix_matches = Vec::new();
            let mut substr_matches = Vec::new();
            for def in settings_registry::SETTINGS {
                let lower = def.name.to_lowercase();
                let current = snapshot
                    .as_ref()
                    .map(|s| (def.get)(s))
                    .unwrap_or_else(|| "?".to_owned());
                let description = format!("[{current}] {}", def.description);
                let item = CompletionItem::new(def.name, description);
                if needle.is_empty() || lower.starts_with(&needle) {
                    prefix_matches.push(item);
                } else if lower.contains(&needle) {
                    substr_matches.push(item);
                }
            }
            prefix_matches.extend(substr_matches);
            prefix_matches
        }
        2 => {
            let Some(def) = settings_registry::find(args[0]) else {
                return Vec::new();
            };
            let needle = args[1].to_lowercase();
            let mut prefix_matches = Vec::new();
            let mut substr_matches = Vec::new();
            for v in def.values {
                let lower = v.value.to_lowercase();
                let item = CompletionItem::new(v.value, v.description);
                if needle.is_empty() || lower.starts_with(&needle) {
                    prefix_matches.push(item);
                } else if lower.contains(&needle) {
                    substr_matches.push(item);
                }
            }
            prefix_matches.extend(substr_matches);
            prefix_matches
        }
        _ => Vec::new(),
    })
}

fn parsed_action_arguments(
    args: &std::collections::BTreeMap<String, tau_actions::ParsedArgValue>,
) -> CborValue {
    CborValue::Map(
        args.iter()
            .map(|(name, value)| {
                let value = match value {
                    tau_actions::ParsedArgValue::String(value) => CborValue::Text(value.clone()),
                    tau_actions::ParsedArgValue::Integer(value) => {
                        CborValue::Integer((*value).into())
                    }
                };
                (CborValue::Text(name.clone()), value)
            })
            .collect(),
    )
}

/// Parses `:prompt import template <id>` and returns the configured prompt
/// replacement or a user-visible validation message.
pub(crate) fn custom_prompt_replacement(
    text: &str,
    prompts: &[tau_proto::HarnessCustomPrompt],
) -> Option<Result<String, String>> {
    let mut parts =
        tau_cli_term::strip_command_path(text, PROMPT_IMPORT_TEMPLATE)?.split_whitespace();
    let id = parts.next();
    let extra = parts.next();
    match (id, extra) {
        (Some(id), None) => match prompts.iter().find(|prompt| prompt.id == id) {
            Some(prompt) => Some(Ok(prompt.text.clone())),
            None => Some(Err(format!(
                "unknown custom prompt `{id}`{}",
                custom_prompt_hint(prompts)
            ))),
        },
        (None, None) => Some(Err(if prompts.is_empty() {
            "no custom prompts are configured".to_owned()
        } else {
            format!(
                "usage: :prompt import template <id>; available: {}",
                custom_prompt_ids(prompts)
            )
        })),
        _ => Some(Err("usage: :prompt import template <id>".to_owned())),
    }
}

/// Returns whether input starts with the complete template-import command.
pub(crate) fn is_custom_prompt_command(text: &str) -> bool {
    tau_cli_term::strip_command_path(text, PROMPT_IMPORT_TEMPLATE).is_some()
}

/// Parses a custom prompt command after taking its payload snapshot only when
/// needed.
pub(crate) fn custom_prompt_replacement_from_snapshot(
    text: &str,
    snapshot: impl FnOnce() -> Vec<tau_proto::HarnessCustomPrompt>,
) -> Option<Result<String, String>> {
    if !is_custom_prompt_command(text) {
        return None;
    }
    let prompts = snapshot();
    custom_prompt_replacement(text, &prompts)
}

fn custom_prompt_hint(prompts: &[tau_proto::HarnessCustomPrompt]) -> String {
    if prompts.is_empty() {
        String::new()
    } else {
        format!("; available: {}", custom_prompt_ids(prompts))
    }
}

fn custom_prompt_ids(prompts: &[tau_proto::HarnessCustomPrompt]) -> String {
    prompts
        .iter()
        .map(|prompt| prompt.id.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn leading_command_token(text: &str) -> Option<&str> {
    let command = text.split_whitespace().next()?;
    command.starts_with(':').then_some(command)
}

pub(crate) fn redacted_command_echo_line(text: &str) -> Cow<'_, str> {
    redact_sensitive_action_line(text).map_or(Cow::Borrowed(text), Cow::Owned)
}

pub(crate) fn redacted_prompt_history_line<'a>(line: &'a str, text: &str) -> Cow<'a, str> {
    redact_sensitive_action_line(text).map_or(Cow::Borrowed(line), Cow::Owned)
}

/// Returns the safe composition form for draft publication and local history.
pub(crate) fn redact_sensitive_draft(text: &str) -> Option<String> {
    let text = text.trim_start();
    // Like literal-colon submission, ignore exactly one colon from "::".
    let text = if text.starts_with("::") {
        &text[1..]
    } else {
        text
    };
    redact_sensitive_action_line(text)
}

fn redact_sensitive_action_line(text: &str) -> Option<String> {
    let mut parts = text.split_whitespace();
    let root = parts.next()?;
    let auth = parts.next()?;
    if root == ":gccp" && auth == "connect" {
        return Some(":gccp connect <redacted>".to_owned());
    }
    let provider = parts.next()?;
    let finish = parts.next()?;
    if root == ":email" && auth == "auth" && provider == "google" && finish == "finish" {
        Some(":email auth google finish <redacted>".to_owned())
    } else {
        None
    }
}

fn is_harness_prompt_command(action: &str) -> bool {
    action == ":skill" || action.starts_with(":skill:")
}

fn handle_recorded_line_with_handlers(
    text: &str,
    submission: tau_cli_term::PromptSubmission,
    handlers: &mut impl RecordedLineHandlers,
) -> Result<Option<InputLoopExit>, CliError> {
    match handlers.handle_known_command(text)? {
        CommandOutcome::NotHandled => match handlers.handle_dynamic_action(text) {
            CommandOutcome::NotHandled => {
                // This is only a candidate leading command-token detector. It
                // must run after CLI-owned commands, dynamic
                // extension actions, and harness-owned prompt
                // commands such as `:skill` are excluded so
                // each owner keeps its routing contract.
                if let Some(action) = leading_command_token(text)
                    && !is_harness_prompt_command(action)
                {
                    handlers.command_feedback(&format!("unknown command `{action}`"));
                    Ok(None)
                } else {
                    Ok(handlers.submit_prompt(text, submission))
                }
            }
            CommandOutcome::Continue => Ok(None),
            CommandOutcome::Exit(exit) => Ok(Some(exit)),
        },
        CommandOutcome::Continue => Ok(None),
        CommandOutcome::Exit(exit) => Ok(Some(exit)),
    }
}

fn handle_submitted_line_with_handlers(
    line: &str,
    submission: tau_cli_term::PromptSubmission,
    handlers: &mut impl SubmittedLineHandlers,
) -> Result<Option<InputLoopExit>, CliError> {
    let text = line.trim();
    let canonical_line = tau_cli_term::canonical_literal_colon_prompt(line);
    let canonical_text = canonical_line.as_deref().map_or(text, str::trim);
    let redacted = redact_sensitive_action_line(canonical_text);
    if let Some(safe) = &redacted {
        handlers.replace_last_submitted_prompt(safe.clone());
    }
    // The terminal already owns a history entry. Keep its safe presentation
    // even when admission restores the original line to the active editor.
    if !matches!(
        text,
        ":quit" | ":q" | ":quit-force" | ":quit-session" | ":detach" | ":cancel"
    ) && handlers.restore_input_if_subscription_blocked(line)
    {
        handlers.finalize_last_submitted_prompt_history();
        return Ok(None);
    }
    if text.is_empty() {
        let result = if line.is_empty() && submission == tau_cli_term::PromptSubmission::Submit {
            handlers.submit_prompt(line, submission)
        } else {
            None
        };
        handlers.finalize_last_submitted_prompt_history();
        return Ok(result);
    }

    // Record history before routing, which may refuse the line and restore
    // the raw input to the editor.
    let history_line = handlers
        .submitted_terminal()
        .and_then(tau_cli_term::TermHandle::last_submitted_history_replacement)
        .map_or_else(
            || {
                redacted_prompt_history_line(
                    canonical_line.as_deref().unwrap_or(line),
                    canonical_text,
                )
            },
            Cow::Owned,
        );
    handlers.record_prompt_line(SubmittedLineRecord {
        history_line: &history_line,
        routing_text: text,
    });
    if canonical_line.is_some() {
        let submitted_text = redacted.map_or(Cow::Borrowed(canonical_text), Cow::Owned);
        let result = handlers.submit_literal_prompt(&submitted_text, submission);
        handlers.finalize_last_submitted_prompt_history();
        return Ok(result);
    }

    // Echo local commands before they produce validation errors or exit.
    if handlers.is_known_command_or_action(text) {
        handlers.command_echo(&redacted_command_echo_line(text));
    }
    let result = if text.starts_with('!') && handlers.submit_shell(line) {
        Ok(None)
    } else {
        handle_recorded_line_with_handlers(text, submission, handlers)
    };
    handlers.finalize_last_submitted_prompt_history();
    result
}

pub(crate) fn is_known_static_command(text: &str) -> bool {
    if [
        PROMPT_IMPORT_TEMPLATE,
        PROMPT_RESPOND,
        PROMPT_RESPOND_HISTORY,
        PROMPT_EXPORT_CLIPBOARD,
        BLOB_EXPORT_CLIPBOARD,
        BLOB_EDIT,
    ]
    .into_iter()
    .any(|path| tau_cli_term::strip_command_path(text, path).is_some())
    {
        return true;
    }
    let command = text.split_whitespace().next().unwrap_or(text);
    if command == ":skill" || command.starts_with(":skill:") {
        return true;
    }
    matches!(
        command,
        ":quit"
            | ":q"
            | ":quit-session"
            | ":cancel"
            | ":retry"
            | ":extension"
            | ":detach"
            | crate::binding_commands::ROOT
            | ":session-stats"
            | ":tree"
            | ":compact"
            | ":fast"
            | PROVIDER_COMMAND
            | ":provider-auth"
            | ":agent"
            | ":new"
            | ":name"
            | ":ephemeral"
            | ":suspend"
            | ":resume"
            | ":set"
            | ":theme"
            | ":role"
            | ":model"
            | ":effort"
            | ":version"
            | crate::debug_commands::ROOT
    )
}

/// Preserves the attachment fail-stop used by the ordinary external editor.
fn prompt_editor_error(error: std::io::Error) -> CliError {
    if let Some(diagnostic) = tau_cli_term::foreground_restoration_diagnostic(&error) {
        CliError::ForegroundOwnershipUnconfirmed {
            message: error.to_string(),
            diagnostic,
        }
    } else if tau_cli_term::is_output_failure(&error) {
        CliError::TerminalOutputFailed(error.to_string())
    } else {
        CliError::Io(error)
    }
}

/// Parse and dispatch `:set <name> <value>`. Validation lives here
/// (input-loop thread) so the renderer can trust `RendererCmd::Set`
/// to always be a known name and an allowed value.
fn handle_set_command(
    text: &str,
    handle: &tau_cli_term::TermHandle,
    renderer_tx: &LocalRendererSender,
    print_local: &impl Fn(&str),
) {
    use crate::settings_registry;

    let rest = text.strip_prefix(":set").unwrap_or("").trim();
    let mut parts = rest.split_whitespace();
    let name = parts.next();
    let value = parts.next();
    let extra = parts.next();

    let usage = || {
        let names: Vec<&str> = settings_registry::SETTINGS.iter().map(|s| s.name).collect();
        print_local(&format!(":set <name> <value>; names: {}", names.join(", ")));
    };

    let (Some(name), Some(value)) = (name, value) else {
        usage();
        return;
    };
    if extra.is_some() {
        print_local(":set: too many arguments");
        return;
    }
    let Some(def) = settings_registry::find(name) else {
        print_local(&format!(":set: unknown setting `{name}`"));
        return;
    };
    if !(def.validate)(value) {
        let allowed: Vec<&str> = def.values.iter().map(|v| v.value).collect();
        let hint = if allowed.is_empty() {
            def.value_hint.to_owned()
        } else {
            format!("{}; suggested: {}", def.value_hint, allowed.join(", "))
        };
        print_local(&format!(":set {name}: invalid value `{value}` ({hint})"));
        return;
    }
    if name == "editing-mode"
        && let Some(mode) = path_tau_config_settings::EditingMode::parse(value)
    {
        // Apply on the input owner before dispatching the next queued key.
        handle.set_helix_dpc(mode == path_tau_config_settings::EditingMode::HelixDpc);
    }
    let _ = renderer_tx.send(RendererCmd::Set {
        name: name.to_owned(),
        value: value.to_owned(),
    });
}

fn run_provider_auth(
    provider: &str,
    print_local: &impl Fn(&str),
    register: impl FnOnce(&[String]) -> Result<(), String>,
) {
    print_local("starting provider registration; follow prompts in the terminal");
    if !provider.is_empty() {
        print_local(
            "provider arguments are no longer accepted; the add flow will prompt for provider kind and name",
        );
    }
    let args = vec!["add".to_owned()];
    match register(&args) {
        Ok(()) => print_local("provider profile saved; new prompts will use updated credentials"),
        Err(error) => print_local(&format!("provider registration failed: {error}")),
    }
}

#[cfg(test)]
mod provider_auth_tests;
#[cfg(test)]
mod role_cycle_tests;
const UI_SESSION_ADMISSION_TIMEOUT: Duration = crate::ui_client::UI_SESSION_ADMISSION_TIMEOUT;
