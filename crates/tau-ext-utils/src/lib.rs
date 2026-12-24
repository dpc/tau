//! First-party utility extension.
//!
//! The extension provides active-only `timer` reminders and a default-enabled
//! `papercut` reporter. Timers reconstruct session-scoped state from replayed
//! tool and prompt facts; papercuts append independent diagnostic JSONL records
//! through harness-managed per-instance storage.

mod blob_image;
mod cron_schedule;
mod daily_schedule;
mod host_timezone;
pub mod papercut_history;
mod presets;
mod read_audio;
mod read_image;
#[cfg(test)]
mod tests;
mod timer_fire;
mod wall_clock_schedule;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

use cron_schedule::CronSchedule;
use daily_schedule::{DailySchedule, WallClockZone};
use host_timezone::{HostTimezoneProvider, SystemHostTimezoneProvider};
use jiff::tz::TimeZone;
use tau_client::{
    ClientHandle, ClientResult, ExtensionBuilder, ExtensionDataClient, ManualExtensionRuntime,
    ManualRuntimeInput, TauExtension, TauExtensionRunner,
};
use tau_proto::{
    AgentId, AgentPromptSubmitted, AgentReplayComplete, CborValue, Event, EventName, EventSelector,
    ExtInternalPromptSubmitRequest, ExtensionDataPath, ExtensionDataRequestOp, ExtensionDataScope,
    ExtensionDataValue, HarnessInputMessage, PromptSubmissionSource, ToolCallId, ToolError,
    ToolResult, ToolResultKind, ToolSpec, ToolStarted, ToolType, ToolUseState, ToolUseStats,
    ToolUseStatus, UnixMicros,
};
use wall_clock_schedule::WallClockSchedule;

/// Protocol/logging name for the utility extension.
pub const EXTENSION_NAME: &str = "tau-ext-utils";
/// Model-visible timer tool name.
pub const TIMER_TOOL_NAME: &str = "timer";
/// Model-visible best-effort diagnostic reporting tool name.
pub const PAPERCUT_TOOL_NAME: &str = "papercut";
/// Model-visible active papercut metadata tool.
pub const PAPERCUT_LIST_TOOL_NAME: &str = "papercut_list";
/// Model-visible full active papercut history tool.
pub const PAPERCUT_READ_TOOL_NAME: &str = "papercut_read";
/// Model-visible validated active papercut archive tool.
pub const PAPERCUT_ARCHIVE_TOOL_NAME: &str = "papercut_archive";
/// Model-visible blob image inspection tool name.
pub const READ_IMAGE_TOOL_NAME: &str = "read_image";
const PAPERCUT_MODEL_GUIDANCE: &str = "Use the `papercut` tool to report an incidental problem with Tau, its tools, or the environment, including behavior that seems confusing or suspicious. Make one concise, best-effort report while continuing the primary task.";

/// Canonical JSONL filename owned by the standard papercut reporter.
pub const PAPERCUT_FILE_NAME: &str = tau_proto::PAPERCUT_FILE_NAME;
/// Schema version emitted by the standard papercut reporter.
pub const PAPERCUT_SCHEMA_VERSION: u64 = 1;
const MAX_PAPERCUT_REPORT_CHARS: usize = 4096;
const MAX_PAPERCUT_REPORT_BYTES: usize = 16 * 1024;
const MAX_TIMERS_PER_AGENT: usize = 32;
const MAX_TIMERS_TOTAL: usize = 128;
const MAX_MESSAGE_BYTES: usize = 4096;
const MAX_TIMER_ID_BYTES: usize = 64;
const MIN_DELAY_SECONDS: u64 = 10;
const MIN_INTERVAL_SECONDS: u64 = 60;
const MAX_DELAY_SECONDS: u64 = 10 * 365 * 24 * 60 * 60;
const MAX_LIST_TIMERS: usize = 64;
/// Maximum wait also bounding live host-timezone polling cadence.
const MAX_TIMER_WAIT: Duration = Duration::from_secs(60);
const HOST_TIMEZONE_REFRESH_SECONDS: u64 = 60;
const MAX_INPUT_BATCH: usize = 64;

/// Run the extension on stdin/stdout.
///
/// # Errors
///
/// Returns protocol I/O, handshake, or handler errors that prevent the
/// extension from continuing.
pub fn run_stdio() -> Result<(), Box<dyn Error>> {
    tau_client::init_logging_for("tau_ext_utils");
    tracing::info!(
        target: "tau_ext_utils",
        package = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
        revision = tau_client::package_build_identity!().revision.as_deref().unwrap_or("unknown"),
        "extension startup identity"
    );
    run(std::io::stdin(), std::io::stdout())
}

/// Run the extension over caller-provided protocol streams.
///
/// # Errors
///
/// Returns protocol I/O, handshake, or handler errors that prevent the
/// extension from continuing.
pub fn run<R, W>(reader: R, writer: W) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let hello = tau_proto::Hello {
        declaration_inspection: false,
        build_identity: Some(tau_client::package_build_identity!()),
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: EXTENSION_NAME.parse()?,
        client_kind: tau_proto::ClientKind::Tool,
        expected_session_id: None,
        capabilities: Vec::new(),
    };
    let Some(connection) = tau_client::prepare_inspection(reader, writer, hello, |configure| {
        let config = configure
            .config
            .deserialized::<UtilsConfig>()
            .map_err(|_| tau_client::ClientError::handler("invalid utility configuration"))?;
        Ok(tau_proto::InspectionComplete {
            tools: tool_registrations(
                config.papercut.enable,
                config.papercut_history.enable,
                configure.harness_protocol_version,
            ),
            ..Default::default()
        })
    })?
    else {
        return Ok(());
    };
    connection.run(UtilsExtension, run_configured)?
}

/// Enter operational startup only after the bootstrap selected runtime purpose.
fn run_configured<R, W>(
    runner: TauExtensionRunner<UtilsExtension>,
    reader: R,
    writer: W,
) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let mut runtime =
        runner.start_manual_loop_deferred_startup_with_state(reader, writer, TimerRuntime::new)?;
    let Some(configure) = read_initial_config(&mut runtime)? else {
        let _state = runtime.finish_detached();
        return Ok(());
    };
    let config = match configure.config.deserialized::<UtilsConfig>() {
        Ok(config) => config,
        Err(error) => {
            runtime.handle().config_error(error.to_string())?;
            TimerRuntime::run(runtime)?;
            return Ok(());
        }
    };
    runtime.state_mut().configure_timer_publisher(
        configure.instance_name.clone(),
        configure.harness_protocol_version,
    );
    runtime.state_mut().papercut_history_supported =
        supports_papercut_history(configure.harness_protocol_version);
    if config.papercut.enable {
        let storage = RpcPapercutStorage {
            client: runtime.extension_data_client(),
        };
        runtime.state_mut().papercut_storage = Some(Box::new(storage));
    }
    if config.papercut_history.enable {
        let client = runtime.extension_data_client();
        runtime.state_mut().papercut_history_storage =
            Some(Box::new(RpcPapercutHistoryStorage { client }));
    }
    send_startup(
        &mut runtime,
        config.papercut.enable,
        config.papercut_history.enable,
        configure.harness_protocol_version,
    )?;
    tracing::info!(
        target: "tau_ext_utils",
        papercut_enabled = config.papercut.enable,
        "utils configured"
    );
    TimerRuntime::run(runtime)?;
    Ok(())
}

struct UtilsExtension;

impl TauExtension for UtilsExtension {
    type State = TimerRuntime;

    fn name(&self) -> &'static str {
        EXTENSION_NAME
    }

    fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
        builder.build_identity(tau_client::package_build_identity!());
    }
}

/// Runtime and folded timer state owned by the single-threaded manual loop.
struct TimerRuntime {
    /// Publisher stamped on our timer prompt facts by the harness.
    instance_name: Option<tau_proto::ExtensionName>,
    /// The wire can preserve timer provenance on prompt facts.
    timer_fired_supported: bool,
    /// History has finished but a committed main-timer install is still due.
    awaiting_presets: Option<AgentId>,
    /// Main-agent timer calls in delivery order while preset installation is
    /// pending.
    held_timer_calls: Vec<(ToolStarted, UnixMicros)>,
    /// Outbound handle used by due-timer firing outside ordinary handlers.
    handle: Option<ClientHandle>,
    /// Active timers keyed by `(agent_id, timer_id)`.
    timers: HashMap<TimerKey, TimerEntry>,
    /// Source used to read one host-local timezone snapshot per refresh.
    timezone_provider: Box<dyn HostTimezoneProvider>,
    /// Last successfully read host-local timezone and rules.
    local_timezone: Option<TimeZone>,
    /// Active local deadlines need a pass using the cached timezone snapshot.
    local_deadlines_dirty: bool,
    /// Monotonic instant of the last host-timezone refresh attempt.
    timezone_checked_at: Option<Instant>,
    /// Replayed live timer invocations awaiting their terminal success/error.
    pending_invocations: HashMap<ToolCallId, PendingInvocation>,
    /// Agents whose restore boundary succeeded and may receive timer prompts.
    replay_complete_agents: HashSet<AgentId>,
    /// Agents whose last emitted complete indicator set contained
    /// TimerScheduled.
    reported_timer_agents: HashSet<AgentId>,
    /// Configured wire name for timer calls after optional tool-prefix scoping.
    timer_tool_name: Option<tau_proto::ToolName>,
    /// Configured wire name for papercut calls after optional tool-prefix
    /// scoping.
    papercut_tool_name: Option<tau_proto::ToolName>,
    /// Opt-in history tool wire names, including configured prefix scoping.
    papercut_history_tool_names: Vec<(tau_proto::ToolName, PapercutHistoryAction)>,
    /// Configured wire name for blob image reads.
    read_image_tool_name: Option<tau_proto::ToolName>,
    /// Present only with a harness that gates native audio.
    read_audio_tool_name: Option<tau_proto::ToolName>,
    /// Harness-authoritative immutable session identifier for papercut
    /// attribution.
    bound_session_id: Option<tau_proto::SessionId>,
    /// Whether session-owned work remains active before terminal shutdown.
    session_active: bool,
    /// Optional per-instance User-scope append service enabled by extension
    /// configuration.
    papercut_storage: Option<Box<dyn PapercutStorage>>,
    /// Optional User-scope history RPC, never needed for ordinary reporting.
    papercut_history_storage: Option<Box<dyn PapercutHistoryStorage>>,
    /// Whether Configure identified a harness capable of locked history RPC.
    papercut_history_supported: bool,
    /// Blob-backed image reads and bounded decoder lifecycle.
    blob_images: Option<blob_image::BlobImageManager>,
}

/// Closed operator configuration for this extension instance.
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct UtilsConfig {
    /// Best-effort papercut reporter configuration.
    papercut: PapercutConfig,
    /// Opt-in access to active history and its whole-file archive.
    papercut_history: PapercutHistoryConfig,
}

/// Operator switch for all three history tools, default-off independently of
/// the existing default-on reporter.
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PapercutHistoryConfig {
    /// Expose active-history list, read, and archive tools when true.
    enable: bool,
}

/// Operator configuration controlling the model-visible papercut tool.
#[derive(serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PapercutConfig {
    /// Exposes the papercut tool and its prompt guidance when true.
    enable: bool,
}

impl Default for PapercutConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

/// Harness-mediated append operation used by the papercut reporter.
trait PapercutStorage {
    /// Append one complete JSONL record to the reporter-owned file.
    fn append_papercut(&self, contents: Vec<u8>) -> Result<(), String>;
}

/// Locked User-scope snapshot and conditional archive operations.
trait PapercutHistoryStorage {
    /// Return an absent or complete active reporter snapshot.
    fn read(&self) -> Result<Option<Vec<u8>>, String>;
    /// Archive only the previously validated exact bytes.
    fn archive(&self, expected_generation: &str) -> Result<String, String>;
}

/// Harness-mediated papercut history operations in the reporter's own scope.
struct RpcPapercutHistoryStorage {
    /// Existing extension data client bound to this configured instance.
    client: ExtensionDataClient,
}

impl PapercutHistoryStorage for RpcPapercutHistoryStorage {
    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        match self.client.request(
            ExtensionDataScope::User,
            ExtensionDataRequestOp::ReadPapercuts,
        ) {
            Ok(ExtensionDataValue::ReadPapercuts { contents }) => Ok(contents),
            Ok(other) => Err(format!("unexpected papercut read result: {other:?}")),
            Err(error) => Err(error.to_string()),
        }
    }

    fn archive(&self, expected_generation: &str) -> Result<String, String> {
        match self.client.request(
            ExtensionDataScope::User,
            ExtensionDataRequestOp::ArchivePapercuts {
                expected_generation: expected_generation.to_owned(),
            },
        ) {
            Ok(ExtensionDataValue::ArchivePapercuts { archive }) => Ok(archive.into_string()),
            Ok(other) => Err(format!("unexpected papercut archive result: {other:?}")),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Active-history operation selected by its prefixed declared wire name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PapercutHistoryAction {
    /// Show safe attribution and timestamps, without report bodies.
    List,
    /// Show complete active reports as copyable Markdown.
    Read,
    /// Archive all validated active reports without deleting their bytes.
    Archive,
}

/// Model output and collapsed-row statistics for a successful history call.
#[derive(Debug)]
struct PapercutHistoryResult {
    /// The unchanged model-visible result.
    output: CborValue,
    /// Report count and body size, when the tool returns text.
    stats: ToolUseStats,
}

/// Measure the text body as displayed, excluding response headers.
fn papercut_history_stats(count: usize, body: &str) -> ToolUseStats {
    ToolUseStats {
        matches: Some(count as u64),
        lines: Some(body.lines().count() as u64),
        bytes: Some(body.len() as u64),
    }
}

/// Older or unknown harness revisions cannot decode history RPC variants.
fn supports_papercut_history(version: Option<tau_proto::ProtocolVersion>) -> bool {
    version.is_some_and(|version| {
        version.major == tau_proto::PROTOCOL_VERSION.major
            && version >= tau_proto::ProtocolVersion::new(10, 1)
    })
}

/// Production papercut storage using the general per-instance User-scope data
/// RPC.
struct RpcPapercutStorage {
    /// Correlated client used to make the harness extension-data request.
    client: ExtensionDataClient,
}

impl PapercutStorage for RpcPapercutStorage {
    fn append_papercut(&self, contents: Vec<u8>) -> Result<(), String> {
        match self.client.request(
            ExtensionDataScope::User,
            ExtensionDataRequestOp::AppendFile {
                path: ExtensionDataPath::new(PAPERCUT_FILE_NAME),
                contents,
            },
        ) {
            Ok(ExtensionDataValue::AppendFile) => Ok(()),
            Ok(other) => Err(format!(
                "unexpected extension data append result: {other:?}"
            )),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// One stable, compact record persisted by an accepted papercut report.
///
/// The standard reporter and `tau dev papercut` share this JSONL contract. The
/// schema field remains explicit so readers fail closed when a later format
/// changes its semantics.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct PapercutRecord {
    /// Schema version for batch readers.
    schema: u64,
    /// Harness-routed tool caller identity.
    agent_id: AgentId,
    /// Current harness-authored session identity.
    session_id: tau_proto::SessionId,
    /// Tool operation wall-clock time in Unix microseconds.
    timestamp_us: UnixMicros,
    /// Model-supplied concise report text.
    report: String,
}

impl PapercutRecord {
    /// Constructs one current-schema record from harness-authoritative
    /// attribution.
    #[must_use]
    pub fn new(
        agent_id: AgentId,
        session_id: tau_proto::SessionId,
        timestamp_us: UnixMicros,
        report: String,
    ) -> Self {
        Self {
            schema: PAPERCUT_SCHEMA_VERSION,
            agent_id,
            session_id,
            timestamp_us,
            report,
        }
    }

    /// Returns the harness-routed reporting agent.
    #[must_use]
    pub fn agent_id(&self) -> &AgentId {
        &self.agent_id
    }

    /// Returns the harness-authored session current at report time.
    #[must_use]
    pub fn session_id(&self) -> &tau_proto::SessionId {
        &self.session_id
    }

    /// Returns the report operation time.
    #[must_use]
    pub fn timestamp_us(&self) -> UnixMicros {
        self.timestamp_us
    }

    /// Returns the model-supplied report text.
    #[must_use]
    pub fn report(&self) -> &str {
        &self.report
    }

    /// Parses one v1 JSONL record and rejects unsupported schema versions.
    ///
    /// # Errors
    ///
    /// Returns [`PapercutRecordParseError`] when JSON, typed attribution, or
    /// timestamp decoding fails, or when the record schema is unsupported.
    pub fn parse_json_line(line: &str) -> Result<Self, PapercutRecordParseError> {
        let wire: PapercutRecordWire =
            serde_json::from_str(line).map_err(|_| PapercutRecordParseError::Invalid)?;
        if wire.schema != PAPERCUT_SCHEMA_VERSION {
            return Err(PapercutRecordParseError::UnsupportedSchema);
        }
        Ok(Self::new(
            wire.agent_id,
            wire.session_id,
            wire.timestamp_us,
            wire.report,
        ))
    }
}

/// Failure while decoding one standard papercut JSONL record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PapercutRecordParseError {
    /// The line was not valid JSON or did not contain valid typed record
    /// fields.
    Invalid,
    /// The line named a schema version other than the current v1 format.
    UnsupportedSchema,
}

impl std::fmt::Display for PapercutRecordParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "papercut record is invalid",
            Self::UnsupportedSchema => "papercut record uses an unsupported schema",
        })
    }
}

impl std::error::Error for PapercutRecordParseError {}

/// Private wire shape decoded before constructing an invariant-preserving
/// record.
#[derive(serde::Deserialize)]
struct PapercutRecordWire {
    /// Schema version supplied by the persisted JSONL line.
    schema: u64,
    /// Harness-routed tool caller identity.
    agent_id: AgentId,
    /// Harness-authored session identity.
    session_id: tau_proto::SessionId,
    /// Report operation wall-clock time.
    timestamp_us: UnixMicros,
    /// Model-supplied concise report text.
    report: String,
}

/// Stable map key for one active timer.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct TimerKey {
    /// Agent that owns the timer.
    agent_id: AgentId,
    /// Timer id unique within that agent.
    timer_id: String,
}

/// Active timer reconstructed from session-scoped history.
#[derive(Clone, Debug, Eq, PartialEq)]
struct TimerEntry {
    /// Stable identity of this schedule, independent of publisher renames.
    generation: blake3::Hash,
    /// Agent that owns the timer.
    agent_id: AgentId,
    /// Stable path-safe timer id.
    timer_id: String,
    /// One-shot, fixed-interval, or wall-clock timing state.
    recurrence: TimerRecurrence,
    /// Internal prompt message to submit when the timer fires.
    message: String,
    /// Number of prompt submissions this timer has already fired.
    fired_count: u64,
}

impl TimerEntry {
    /// Whether the timer tracks the host's local clock.
    fn is_local_wall_clock(&self) -> bool {
        matches!(&self.recurrence, TimerRecurrence::WallClock { schedule, .. } if !schedule.is_utc())
    }

    /// Return the current due timestamp, or `None` while timezone recovery
    /// waits.
    fn next_fire_at(&self) -> Option<UnixMicros> {
        match &self.recurrence {
            TimerRecurrence::OneShot { next_fire_at }
            | TimerRecurrence::Interval { next_fire_at, .. } => Some(*next_fire_at),
            TimerRecurrence::WallClock {
                deadline: WallClockDeadline::At(next_fire_at),
                ..
            } => Some(*next_fire_at),
            TimerRecurrence::WallClock {
                deadline: WallClockDeadline::AwaitingTimezone,
                ..
            } => None,
        }
    }

    /// Replace the resolved due timestamp for recurring timing state.
    fn set_next_fire_at(&mut self, next: UnixMicros) {
        match &mut self.recurrence {
            TimerRecurrence::OneShot { next_fire_at }
            | TimerRecurrence::Interval { next_fire_at, .. } => *next_fire_at = next,
            TimerRecurrence::WallClock { deadline, .. } => *deadline = WallClockDeadline::At(next),
        }
    }
}

/// Recurrence behavior retained by an active timer.
#[derive(Clone, Debug, Eq, PartialEq)]
enum TimerRecurrence {
    /// Remove the timer at this first firing.
    OneShot {
        /// Absolute due timestamp.
        next_fire_at: UnixMicros,
    },
    /// Repeat after a fixed number of seconds.
    Interval {
        /// Absolute due timestamp.
        next_fire_at: UnixMicros,
        /// Fixed recurrence length.
        interval_seconds: u64,
    },
    /// Repeat at one UTC or host-local wall-clock time each day.
    WallClock {
        /// Validated wall-clock request.
        schedule: WallClockSchedule,
        /// Latest schedule or canonical prompt timestamp already accounted for.
        progress_floor: UnixMicros,
        /// Current resolved deadline or pending host-timezone recovery.
        deadline: WallClockDeadline,
    },
}

/// Deadline state for a wall-clock timer.
#[derive(Clone, Debug, Eq, PartialEq)]
enum WallClockDeadline {
    /// Timer has this absolute next firing.
    At(UnixMicros),
    /// Accepted replay state is waiting for a usable local timezone.
    AwaitingTimezone,
}

/// Source of one successfully recorded schedule mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScheduleMutationSource {
    /// Live tool handling may reject a currently unresolvable local schedule.
    Live,
    /// Replay must retain an accepted local schedule for later recovery.
    Replay,
    /// A configured timer may replace the same ID in the ordinary timer list.
    Preset { replace: bool },
}

/// Replayed timer tool invocation awaiting a terminal result.
#[derive(Clone, Debug)]
struct PendingInvocation {
    /// Agent that owned the original tool call.
    agent_id: AgentId,
    /// Stable tool call id used to correlate terminal results.
    call_id: ToolCallId,
    /// Original tool arguments copied from `tool.started`.
    arguments: CborValue,
    /// Recorded start timestamp used as the stable schedule anchor.
    started_at: UnixMicros,
}

/// Parsed timer tool action.
#[derive(Clone, Debug, Eq, PartialEq)]
enum TimerAction {
    /// Insert or replace an active timer.
    Schedule(ScheduleArgs),
    /// Remove an active timer if present.
    Cancel {
        /// Timer id to cancel for the invoking agent.
        timer_id: String,
    },
    /// Report active timers for the invoking agent.
    List,
}

/// Validated arguments for a `schedule` action.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ScheduleArgs {
    /// Stable path-safe timer id.
    timer_id: String,
    /// Relative or wall-clock timing mode.
    timing: ScheduleTiming,
    /// Internal prompt body to submit when due.
    message: String,
}

/// Validated timing mode for a schedule action.
#[derive(Clone, Debug, Eq, PartialEq)]
enum ScheduleTiming {
    /// Initial delay with optional fixed recurrence.
    Relative {
        /// Initial delay before the first firing.
        delay_seconds: u64,
        /// Optional recurrence interval after each firing.
        interval_seconds: Option<u64>,
    },
    /// Daily, weekly, or crontab recurrence.
    WallClock(WallClockSchedule),
}

/// Successful live timer result and its terminal-only display projection.
struct TimerToolCompletion {
    /// Unchanged model-visible result for the tool invocation.
    result: CborValue,
    /// Bounded terminal metadata rendered by the CLI.
    display: ToolUseState,
}

/// Model result and display-only facts from one successful timer action.
struct TimerActionResult {
    /// Unchanged model-visible result for the action.
    result: CborValue,
    /// Bounded fact that selects the terminal display context.
    outcome: TimerActionOutcome,
}

/// Operation facts needed only to describe a successful terminal display.
enum TimerActionOutcome {
    /// The action's validated arguments already provide sufficient context.
    NoAdditionalContext,
    /// A cancellation found no active timer with the requested id.
    NotActive,
    /// A list result contained this many timer rows.
    Listed {
        /// Number of active timers included in the bounded list result.
        matches: u64,
    },
}

/// Prepared internal prompt for one due timer firing.
#[derive(Clone, Debug, Eq, PartialEq)]
struct FireRecord {
    /// Agent receiving the wakeup prompt.
    agent_id: AgentId,
    /// Timer id that fired.
    timer_id: String,
    /// Prompt text submitted to the agent.
    prompt: String,
    /// Stable prompt correlation id used during replay folding.
    ctx_id: String,
}

impl FireRecord {
    /// Convert one due timer into an explicit `persist=false` wire request.
    fn into_internal_prompt_message(self) -> HarnessInputMessage {
        HarnessInputMessage::emit_transient(Event::ExtInternalPromptSubmitRequest(
            ExtInternalPromptSubmitRequest {
                // Firing owns the timer's delay; the reminder is due at
                // receipt.
                delivery_delay: Some(Duration::ZERO),
                agent_id: self.agent_id,
                content: tau_proto::InternalPromptContent::Notice(
                    tau_proto::ContextNotice::builder(self.prompt),
                ),
                ctx_id: Some(self.ctx_id),
                activation_kind: Some(tau_proto::InternalPromptActivationKind::Timer),
            },
        ))
    }
}

impl TimerRuntime {
    fn new(handle: ClientHandle) -> Self {
        Self {
            handle: Some(handle.clone()),
            timers: HashMap::new(),
            instance_name: None,
            timer_fired_supported: false,
            awaiting_presets: None,
            held_timer_calls: Vec::new(),
            timezone_provider: Box::new(SystemHostTimezoneProvider),
            local_timezone: None,
            local_deadlines_dirty: false,
            timezone_checked_at: None,
            pending_invocations: HashMap::new(),
            replay_complete_agents: HashSet::new(),
            reported_timer_agents: HashSet::new(),
            timer_tool_name: None,
            papercut_tool_name: None,
            papercut_history_tool_names: Vec::new(),
            read_image_tool_name: None,
            read_audio_tool_name: None,
            bound_session_id: None,
            session_active: false,
            papercut_storage: None,
            papercut_history_storage: None,
            papercut_history_supported: false,
            blob_images: Some(blob_image::BlobImageManager::new(handle)),
        }
    }

    fn is_read_image_tool(&self, tool_name: &tau_proto::ToolName) -> bool {
        self.read_image_tool_name.as_ref() == Some(tool_name)
    }

    fn run(mut runtime: ManualExtensionRuntime<Self>) -> ClientResult<()> {
        let waker = runtime.waker();
        runtime
            .state_mut()
            .blob_images
            .as_mut()
            .expect("production image manager")
            .install_waker(waker);
        loop {
            let mut input_empty = false;
            for _ in 0..MAX_INPUT_BATCH {
                let input = match runtime.try_recv() {
                    Ok(input) => input,
                    Err(error) => return finish_with_error(runtime, error),
                };
                match input {
                    tau_client::ManualRuntimePoll::Message(message) => {
                        if matches!(message, tau_proto::HarnessOutputMessage::Disconnect(_)) {
                            if let Some(images) = runtime.state_mut().blob_images.as_mut() {
                                images.shutdown_transport();
                            }
                            let _state = runtime.finish_detached();
                            return Ok(());
                        }
                        if let tau_proto::HarnessOutputMessage::BlobResult(result) = message {
                            if let Some(images) = runtime.state_mut().blob_images.as_mut() {
                                images.handle_result(*result);
                            }
                        } else if let Err(error) = handle_delivery(&mut runtime, message) {
                            return finish_with_error(runtime, error);
                        }
                    }
                    tau_client::ManualRuntimePoll::InputClosed => {
                        if let Some(images) = runtime.state_mut().blob_images.as_mut() {
                            images.shutdown_transport();
                        }
                        let _state = runtime.finish()?;
                        return Ok(());
                    }
                    tau_client::ManualRuntimePoll::Empty => {
                        input_empty = true;
                        break;
                    }
                }
            }
            if let Some(images) = runtime.state_mut().blob_images.as_mut() {
                images.drain();
                if let Some(error) = images.take_output_error() {
                    return finish_with_error(runtime, error);
                }
            }
            if let Err(error) = runtime.state_mut().fire_due_now() {
                return finish_with_error(runtime, error);
            }
            if input_empty {
                runtime.wait_for_wake_timeout(runtime.state().next_deadline_duration());
            }
        }
    }

    fn next_deadline_duration(&self) -> Duration {
        let now = UnixMicros::now();
        self.timers
            .values()
            .filter(|timer| self.replay_complete_agents.contains(&timer.agent_id))
            .filter_map(|timer| timer.next_fire_at())
            .map(|deadline| duration_until(deadline, now))
            .chain(
                self.blob_images
                    .as_ref()
                    .and_then(|images| images.retry_deadline())
                    .map(|at| at.saturating_duration_since(std::time::Instant::now())),
            )
            .min()
            .unwrap_or(MAX_TIMER_WAIT)
            .min(MAX_TIMER_WAIT)
    }

    fn fire_due_now(&mut self) -> ClientResult<()> {
        if self.handle.is_none() {
            return Ok(());
        }
        let before = self.timer_agents();
        let fires = self.collect_due(UnixMicros::now());
        self.sync_timer_indicators_for(before)?;
        for fire in fires {
            let Some(handle) = &self.handle else {
                continue;
            };
            handle.send(fire.into_internal_prompt_message())?;
        }
        Ok(())
    }

    /// Return agents ready to fire at least one scheduled timer once due.
    fn timer_agents(&self) -> HashSet<AgentId> {
        self.timers
            .keys()
            .filter(|key| self.replay_complete_agents.contains(&key.agent_id))
            .map(|key| key.agent_id.clone())
            .collect()
    }

    /// Publish complete indicator sets for every agent whose timer presence
    /// changed.
    fn sync_timer_indicators_for(&mut self, mut candidates: HashSet<AgentId>) -> ClientResult<()> {
        let current = self.timer_agents();
        candidates.extend(current.iter().cloned());
        candidates.extend(self.reported_timer_agents.iter().cloned());
        let mut candidates = candidates.into_iter().collect::<Vec<_>>();
        candidates.sort();
        for agent_id in candidates {
            let present = current.contains(&agent_id);
            if present == self.reported_timer_agents.contains(&agent_id) {
                continue;
            }
            let indicators = present
                .then_some(tau_proto::AgentRuntimeIndicator::TimerScheduled)
                .into_iter()
                .collect();
            let Some(handle) = &self.handle else {
                continue;
            };
            handle.emit_transient(tau_proto::Event::AgentRuntimeIndicatorsDeclared(
                tau_proto::AgentRuntimeIndicatorsDeclared {
                    agent_id: agent_id.clone(),
                    indicators,
                },
            ))?;
            if present {
                self.reported_timer_agents.insert(agent_id);
            } else {
                self.reported_timer_agents.remove(&agent_id);
            }
        }
        Ok(())
    }

    fn collect_due(&mut self, now: UnixMicros) -> Vec<FireRecord> {
        let mut due_keys: HashSet<_> = self
            .timers
            .iter()
            .filter(|(_, timer)| {
                self.replay_complete_agents.contains(&timer.agent_id)
                    && timer
                        .next_fire_at()
                        .is_some_and(|next_fire_at| next_fire_at <= now)
            })
            .map(|(key, _)| key.clone())
            .collect();
        self.refresh_local_wall_clock_deadlines(&due_keys);
        due_keys.extend(
            self.timers
                .iter()
                .filter(|(_, timer)| {
                    self.replay_complete_agents.contains(&timer.agent_id)
                        && timer
                            .next_fire_at()
                            .is_some_and(|next_fire_at| next_fire_at <= now)
                })
                .map(|(key, _)| key.clone()),
        );
        let mut due_keys: Vec<_> = due_keys.into_iter().collect();
        due_keys.sort_by(|a, b| {
            a.agent_id
                .as_ref()
                .cmp(b.agent_id.as_ref())
                .then(a.timer_id.cmp(&b.timer_id))
        });

        let mut fires = Vec::new();
        for key in due_keys {
            let Some(mut timer) = self.timers.remove(&key) else {
                continue;
            };
            timer.fired_count = timer.fired_count.saturating_add(1);
            let mut prompt = format!("Timer `{}` fired: {}", timer.timer_id, timer.message);
            use std::fmt::Write as _;
            let local_timezone = self.local_timezone.as_ref();
            let advance = match &mut timer.recurrence {
                TimerRecurrence::OneShot { .. } => None,
                TimerRecurrence::Interval {
                    next_fire_at,
                    interval_seconds,
                } => {
                    let missed = missed_intervals(*next_fire_at, now, *interval_seconds);
                    Some((
                        add_seconds(*next_fire_at, interval_seconds.saturating_mul(missed)),
                        missed,
                    ))
                }
                TimerRecurrence::WallClock {
                    schedule,
                    progress_floor,
                    deadline: WallClockDeadline::At(next_fire_at),
                } => match schedule.advance_past(*next_fire_at, now, local_timezone) {
                    Ok(advance) => Some(advance),
                    Err(_error) => {
                        tracing::warn!("timer could not resolve its next wall-clock occurrence");
                        self.timers.insert(key, timer);
                        continue;
                    }
                }
                .inspect(|_| {
                    *progress_floor = now;
                }),
                TimerRecurrence::WallClock {
                    deadline: WallClockDeadline::AwaitingTimezone,
                    ..
                } => None,
            };
            if let Some((next_fire_at, missed)) = advance {
                if 1 < missed {
                    let _ = write!(
                        &mut prompt,
                        "\n\nCoalesced {missed} missed scheduled firings while Tau was unavailable."
                    );
                }
                timer.set_next_fire_at(next_fire_at);
                self.timers.insert(key.clone(), timer.clone());
            }
            let ctx_id = self.fire_ctx_id(&timer);
            fires.push(FireRecord {
                agent_id: timer.agent_id,
                timer_id: timer.timer_id,
                prompt,
                ctx_id,
            });
        }
        fires
    }

    /// Apply the cached snapshot to active local deadlines that are not due.
    fn refresh_local_wall_clock_deadlines(&mut self, due: &HashSet<TimerKey>) {
        let has_active_local = self.timers.values().any(|timer| {
            self.replay_complete_agents.contains(&timer.agent_id) && timer.is_local_wall_clock()
        });
        if !has_active_local {
            return;
        }
        self.refresh_host_timezone();
        if self.local_timezone.is_none() || !std::mem::take(&mut self.local_deadlines_dirty) {
            return;
        }
        let local_timezone = self.local_timezone.as_ref();
        for timer in self.timers.values_mut() {
            let key = TimerKey {
                agent_id: timer.agent_id.clone(),
                timer_id: timer.timer_id.clone(),
            };
            if due.contains(&key) || !self.replay_complete_agents.contains(&timer.agent_id) {
                continue;
            }
            let TimerRecurrence::WallClock {
                schedule,
                progress_floor,
                deadline,
            } = &mut timer.recurrence
            else {
                continue;
            };
            if schedule.is_utc() {
                continue;
            }
            match schedule.next_after(*progress_floor, local_timezone) {
                Ok(next_fire_at) => {
                    *deadline = WallClockDeadline::At(next_fire_at);
                }
                Err(_error) => {
                    tracing::warn!(
                        "wall-clock timer could not follow the changed host local timezone"
                    )
                }
            }
        }
    }

    /// Refresh the runtime-owned host timezone on a monotonic one-minute
    /// cadence.
    fn refresh_host_timezone(&mut self) {
        let now = Instant::now();
        let due = self
            .timezone_checked_at
            .is_none_or(|checked| HOST_TIMEZONE_REFRESH_SECONDS <= checked.elapsed().as_secs());
        if !due {
            return;
        }
        self.timezone_checked_at = Some(now);
        match self.timezone_provider.current_timezone() {
            Ok(timezone) => {
                self.local_timezone = Some(timezone);
                self.local_deadlines_dirty = true;
            }
            Err(_error) => {
                tracing::warn!("host local timezone refresh failed");
            }
        }
    }

    fn handle_started_replay(&mut self, started: &ToolStarted, recorded_at: Option<UnixMicros>) {
        if !self.is_timer_tool(&started.tool_name) {
            return;
        }
        self.pending_invocations.insert(
            started.call_id.clone(),
            PendingInvocation {
                agent_id: started.agent_id.clone(),
                call_id: started.call_id.clone(),
                arguments: started.arguments.clone(),
                started_at: recorded_at.unwrap_or_else(UnixMicros::now),
            },
        );
    }

    fn handle_result_replay(&mut self, result: &ToolResult) {
        if !self.is_timer_tool(&result.tool_name) || result.kind != ToolResultKind::Final {
            return;
        }
        let Some(pending) = self.pending_invocations.remove(&result.call_id) else {
            return;
        };
        if self
            .apply_successful_invocation(&pending, ScheduleMutationSource::Replay)
            .is_err()
        {
            tracing::warn!("timer tool result could not be applied during replay");
        }
    }

    fn handle_error_replay(&mut self, call_id: &ToolCallId) {
        self.pending_invocations.remove(call_id);
    }

    fn handle_prompt_replay(
        &mut self,
        prompt: &AgentPromptSubmitted,
        recorded_at: Option<UnixMicros>,
    ) {
        let Some(fire) = timer_fire::parse(prompt) else {
            return;
        };
        let Some(timer) = self.timers.get_mut(&fire.key) else {
            return;
        };
        if !fire.matches(timer, self.timer_fired_supported) {
            return;
        }
        timer.fired_count = timer.fired_count.max(fire.count);
        let base = recorded_at
            .or_else(|| timer.next_fire_at())
            .unwrap_or_else(UnixMicros::now);
        match &mut timer.recurrence {
            TimerRecurrence::OneShot { .. } => {
                self.timers.remove(&fire.key);
            }
            TimerRecurrence::Interval {
                next_fire_at,
                interval_seconds,
            } => {
                if let Some(next) = fire.next {
                    *next_fire_at = (*next_fire_at).max(next);
                } else if *next_fire_at <= base {
                    let steps = missed_intervals(*next_fire_at, base, *interval_seconds);
                    *next_fire_at =
                        add_seconds(*next_fire_at, interval_seconds.saturating_mul(steps));
                }
            }
            TimerRecurrence::WallClock {
                schedule,
                progress_floor,
                deadline,
            } => {
                *progress_floor = if *progress_floor < base {
                    base
                } else {
                    *progress_floor
                };
                match schedule.next_after(*progress_floor, self.local_timezone.as_ref()) {
                    Ok(next_fire_at) => {
                        *deadline = WallClockDeadline::At(next_fire_at);
                    }
                    Err(_error) => {
                        *deadline = WallClockDeadline::AwaitingTimezone;
                        tracing::warn!(
                            "replayed wall-clock timer retained pending timezone recovery"
                        );
                    }
                }
            }
        }
    }

    fn complete_agent_replay(&mut self, done: &AgentReplayComplete) -> ClientResult<()> {
        if self.owns_presets() && done.timer_presets_pending && done.error.is_none() {
            self.awaiting_presets = Some(done.agent_id.clone());
            self.replay_complete_agents.remove(&done.agent_id);
            return Ok(());
        }
        if done.error.is_none() {
            self.enable_agent_timers(&done.agent_id);
            self.sync_timer_indicators_for(HashSet::from([done.agent_id.clone()]))?;
            self.fire_due_now()?;
        } else {
            self.drop_agent_restore_state(&done.agent_id)?;
        }
        Ok(())
    }

    /// Activate an agent and apply any snapshot that passed it during replay.
    fn enable_agent_timers(&mut self, agent_id: &AgentId) {
        self.replay_complete_agents.insert(agent_id.clone());
        if self.local_timezone.is_some()
            && self
                .timers
                .values()
                .any(|timer| &timer.agent_id == agent_id && timer.is_local_wall_clock())
        {
            self.local_deadlines_dirty = true;
        }
    }

    fn clear_session_state(&mut self) {
        self.awaiting_presets = None;
        self.held_timer_calls.clear();
        self.timers.clear();
        self.local_deadlines_dirty = false;
        self.pending_invocations.clear();
        self.replay_complete_agents.clear();
        self.reported_timer_agents.clear();
        self.session_active = false;
    }

    fn is_timer_tool(&self, name: &tau_proto::ToolName) -> bool {
        self.timer_tool_name
            .as_ref()
            .is_some_and(|timer| timer == name)
            || (self.timer_tool_name.is_none() && name.as_str() == TIMER_TOOL_NAME)
    }

    fn is_papercut_tool(&self, name: &tau_proto::ToolName) -> bool {
        self.papercut_tool_name
            .as_ref()
            .is_some_and(|papercut| papercut == name)
    }

    /// Resolve only registered opt-in history tools by their configured names.
    fn papercut_history_action(&self, name: &tau_proto::ToolName) -> Option<PapercutHistoryAction> {
        self.papercut_history_tool_names
            .iter()
            .find_map(|(registered, action)| (registered == name).then_some(*action))
    }

    /// Run one active-only history operation with truthful storage failures.
    fn run_papercut_history(
        &self,
        action: PapercutHistoryAction,
        arguments: &CborValue,
    ) -> Result<PapercutHistoryResult, String> {
        let (expected_generation, index) = papercut_history_arguments(action, arguments)?;
        if !self.session_active {
            return Err("no active session is available".to_owned());
        }
        if !self.papercut_history_supported {
            return Err("papercut history tools require harness protocol 10.1 or newer".to_owned());
        }
        let storage = self
            .papercut_history_storage
            .as_ref()
            .ok_or_else(|| "papercut history storage is unavailable".to_owned())?;
        let contents = storage.read()?;
        let generation = blake3::hash(contents.as_deref().unwrap_or_default()).to_hex();
        if expected_generation.is_some_and(|expected| expected != generation.as_str()) {
            return Err("papercut records changed since listing; list again".to_owned());
        }
        let records = papercut_history::parse_records(contents.as_deref().unwrap_or_default())?;
        match action {
            PapercutHistoryAction::List => {
                let mut output = String::new();
                for (index, record) in records.iter().enumerate() {
                    let _ = write!(&mut output, "{}: ", index + 1);
                    output.push_str(&papercut_history::format_timestamp(record.timestamp_us())?);
                    output.push(' ');
                    output.push_str(record.agent_id().as_str());
                    output.push_str(" [");
                    output.push_str(record.session_id().as_str());
                    output.push_str("]\n");
                }
                Ok(PapercutHistoryResult {
                    stats: papercut_history_stats(records.len(), &output),
                    output: tau_proto::ToolOutput::new()
                        .custom_header("generation", generation.to_string())
                        .custom_header("count", records.len().to_string())
                        .format("index: timestamp agent [session]")
                        .body(output)
                        .into_cbor()
                        .expect("valid papercut listing"),
                })
            }
            PapercutHistoryAction::Read => {
                let record = records
                    .get(index.expect("read requires an index") - 1)
                    .ok_or_else(|| "papercut index is out of range".to_owned())?;
                let output = papercut_history::format_markdown(std::slice::from_ref(record))?;
                Ok(PapercutHistoryResult {
                    stats: papercut_history_stats(1, &output),
                    output: text_result(output),
                })
            }
            PapercutHistoryAction::Archive => {
                let archive = if contents.is_some() {
                    storage.archive(
                        expected_generation.expect("archive arguments require a generation"),
                    )?
                } else {
                    "none".to_owned()
                };
                Ok(PapercutHistoryResult {
                    output: result_fields(vec![
                        ("archived", CborValue::Integer(records.len().into())),
                        ("archive", text_result(archive)),
                    ]),
                    stats: ToolUseStats {
                        matches: Some(records.len() as u64),
                        ..Default::default()
                    },
                })
            }
        }
    }

    fn unload_agent(&mut self, agent_id: &AgentId) {
        if self.awaiting_presets.as_ref() == Some(agent_id) {
            self.awaiting_presets = None;
            self.held_timer_calls.clear();
        }
        self.replay_complete_agents.remove(agent_id);
        self.pending_invocations
            .retain(|_, pending| &pending.agent_id != agent_id);
        self.timers.retain(|key, _| &key.agent_id != agent_id);
        // The harness clears the contribution at unload. A later reload
        // rebuilds timers from replay and publishes a fresh indicator.
        self.reported_timer_agents.remove(agent_id);
    }

    fn drop_agent_restore_state(&mut self, agent_id: &AgentId) -> ClientResult<()> {
        if self.awaiting_presets.as_ref() == Some(agent_id) {
            self.awaiting_presets = None;
            self.held_timer_calls.clear();
        }
        self.replay_complete_agents.remove(agent_id);
        self.pending_invocations
            .retain(|_, pending| &pending.agent_id != agent_id);
        self.timers.retain(|key, _| &key.agent_id != agent_id);
        self.sync_timer_indicators_for(HashSet::from([agent_id.clone()]))
    }

    fn handle_live_tool(
        &mut self,
        invoke: &ToolStarted,
        started_at: UnixMicros,
    ) -> Result<TimerToolCompletion, String> {
        // A live tool call is delivered only after the connection catch-up
        // phase has released live traffic for this agent, so timers
        // scheduled from it may fire even if the harness did not emit a
        // separate live-load replay boundary for a brand-new agent.
        if self.awaiting_presets.as_ref() != Some(&invoke.agent_id) {
            self.replay_complete_agents.insert(invoke.agent_id.clone());
        }
        let pending = PendingInvocation {
            agent_id: invoke.agent_id.clone(),
            call_id: invoke.call_id.clone(),
            arguments: invoke.arguments.clone(),
            started_at,
        };
        let action = parse_action(&pending.arguments, pending.call_id.as_str())?;
        validate_live_action_fields(&action, &pending.arguments)?;
        let display_args = timer_action_display_args(&action);
        // Only scheduling exposes its submitted reminder. Listing and canceling
        // must not copy reminder bodies from the active timer map.
        let payload = match &action {
            TimerAction::Schedule(args) => Some(tau_proto::ToolUsePayload::Text {
                text: args.message.clone(),
            }),
            _ => None,
        };
        let supplied_schedule_id = matches!(&action, TimerAction::Schedule(_))
            && tau_proto::cbor_field(&pending.arguments, "timer_id").is_some();
        let TimerActionResult {
            mut result,
            outcome,
        } = self.apply_timer_action(&pending, action, ScheduleMutationSource::Live)?;
        if supplied_schedule_id {
            result = result_fields(Vec::new());
        }
        self.sync_timer_indicators_for(HashSet::from([pending.agent_id.clone()]))
            .map_err(|error| error.to_string())?;
        let mut display = timer_success_display(display_args, outcome);
        display.payload = payload;
        Ok(TimerToolCompletion { result, display })
    }

    fn store_papercut(
        &self,
        invoke: &ToolStarted,
        now: UnixMicros,
        report: String,
    ) -> Result<(), String> {
        let Some(session_id) = &self.bound_session_id else {
            return Err("no active session is available".into());
        };
        if !self.session_active {
            return Err("no active session is available".into());
        }
        let Some(storage) = &self.papercut_storage else {
            return Err("papercut storage is unavailable".into());
        };
        let record = PapercutRecord::new(invoke.agent_id.clone(), session_id.clone(), now, report);
        let mut line = serde_json::to_vec(&record).map_err(|_error| {
            tracing::warn!("papercut serialization failed");
            "record serialization failed".to_owned()
        })?;
        line.push(b'\n');
        storage.append_papercut(line).map_err(|error| {
            tracing::debug!(%error, "papercut append was not recorded");
            "papercut storage rejected the report".to_owned()
        })
    }

    fn apply_successful_invocation(
        &mut self,
        pending: &PendingInvocation,
        source: ScheduleMutationSource,
    ) -> Result<CborValue, String> {
        let action = parse_action(&pending.arguments, pending.call_id.as_str())?;
        self.apply_timer_action(pending, action, source)
            .map(|result| result.result)
    }

    fn apply_timer_action(
        &mut self,
        pending: &PendingInvocation,
        action: TimerAction,
        source: ScheduleMutationSource,
    ) -> Result<TimerActionResult, String> {
        let agent_id = &pending.agent_id;
        match action {
            TimerAction::Schedule(args) => self
                .schedule_timer(
                    agent_id,
                    args,
                    pending.started_at,
                    source,
                    timer_fire::tool_generation(&pending.call_id),
                )
                .map(|result| TimerActionResult {
                    result,
                    outcome: TimerActionOutcome::NoAdditionalContext,
                }),
            TimerAction::Cancel { timer_id } => Ok(self.cancel_timer(agent_id, &timer_id)),
            TimerAction::List => Ok(self.list_timers(agent_id, UnixMicros::now())),
        }
    }

    fn schedule_timer(
        &mut self,
        agent_id: &AgentId,
        args: ScheduleArgs,
        now: UnixMicros,
        source: ScheduleMutationSource,
        generation: blake3::Hash,
    ) -> Result<CborValue, String> {
        let replacing = self.timers.contains_key(&TimerKey {
            agent_id: agent_id.clone(),
            timer_id: args.timer_id.clone(),
        });
        if !replacing {
            if self.timers.len() >= MAX_TIMERS_TOTAL {
                return Err(format!(
                    "timer limit exceeded: at most {MAX_TIMERS_TOTAL} active timers per session"
                ));
            }
            let count = self
                .timers
                .values()
                .filter(|timer| &timer.agent_id == agent_id)
                .count();
            if MAX_TIMERS_PER_AGENT <= count {
                return Err(format!(
                    "timer limit exceeded: at most {MAX_TIMERS_PER_AGENT} active timers per agent"
                ));
            }
        } else if !matches!(
            source,
            ScheduleMutationSource::Replay | ScheduleMutationSource::Preset { replace: true }
        ) {
            return Err(format!(
                "timer `{}` is already active; cancel it before scheduling a replacement",
                args.timer_id
            ));
        }
        let recurrence = match &args.timing {
            ScheduleTiming::Relative {
                delay_seconds,
                interval_seconds,
            } => {
                let next_fire_at = add_seconds(now, *delay_seconds);
                match interval_seconds {
                    Some(interval_seconds) => TimerRecurrence::Interval {
                        next_fire_at,
                        interval_seconds: *interval_seconds,
                    },
                    None => TimerRecurrence::OneShot { next_fire_at },
                }
            }
            ScheduleTiming::WallClock(schedule) => {
                if !schedule.is_utc() {
                    self.refresh_host_timezone();
                }
                let resolution = schedule.next_after(now, self.local_timezone.as_ref());
                let deadline = match resolution {
                    Ok(next_fire_at) => WallClockDeadline::At(next_fire_at),
                    Err(_error) if source != ScheduleMutationSource::Live => {
                        tracing::warn!(
                            "restored wall-clock timer retained pending timezone recovery"
                        );
                        WallClockDeadline::AwaitingTimezone
                    }
                    Err(error) => return Err(error),
                };
                TimerRecurrence::WallClock {
                    schedule: schedule.clone(),
                    progress_floor: now,
                    deadline,
                }
            }
        };
        let entry = TimerEntry {
            generation,
            agent_id: agent_id.clone(),
            timer_id: args.timer_id.clone(),
            recurrence,
            message: args.message,
            fired_count: 0,
        };
        self.timers.insert(
            TimerKey {
                agent_id: agent_id.clone(),
                timer_id: args.timer_id.clone(),
            },
            entry,
        );
        Ok(result_fields(vec![(
            "timer_id",
            text_result(args.timer_id),
        )]))
    }

    fn cancel_timer(&mut self, agent_id: &AgentId, timer_id: &str) -> TimerActionResult {
        let removed = self
            .timers
            .remove(&TimerKey {
                agent_id: agent_id.clone(),
                timer_id: timer_id.to_owned(),
            })
            .is_some();
        TimerActionResult {
            result: result_fields(vec![("removed", CborValue::Bool(removed))]),
            outcome: if removed {
                TimerActionOutcome::NoAdditionalContext
            } else {
                TimerActionOutcome::NotActive
            },
        }
    }

    fn list_timers(&self, agent_id: &AgentId, now: UnixMicros) -> TimerActionResult {
        let mut timers: Vec<_> = self
            .timers
            .values()
            .filter(|timer| &timer.agent_id == agent_id)
            .collect();
        timers.sort_by_key(|timer| {
            (
                timer.next_fire_at().map(UnixMicros::get),
                timer.timer_id.clone(),
            )
        });
        let lines: Vec<String> = timers
            .into_iter()
            .take(MAX_LIST_TIMERS)
            .map(|timer| {
                let due = timer
                    .next_fire_at()
                    .map(|deadline| duration_until(deadline, now).as_secs());
                match &timer.recurrence {
                    TimerRecurrence::Interval {
                        interval_seconds, ..
                    } => format!(
                        "{}: due in {}s, repeats every {}s",
                        timer.timer_id,
                        due.unwrap_or(0),
                        interval_seconds
                    ),
                    TimerRecurrence::OneShot { .. } => {
                        format!("{}: due in {}s, one-shot", timer.timer_id, due.unwrap_or(0))
                    }
                    TimerRecurrence::WallClock {
                        schedule, deadline, ..
                    } => format!(
                        "{}: {}, {} {}",
                        timer.timer_id,
                        match deadline {
                            WallClockDeadline::At(_) => {
                                format!("due in {}s", due.unwrap_or(0))
                            }
                            WallClockDeadline::AwaitingTimezone =>
                                "awaiting local timezone".to_owned(),
                        },
                        schedule.display_recurrence(),
                        if schedule.is_utc() { "UTC" } else { "local" }
                    ),
                }
            })
            .collect();
        let matches = u64::try_from(lines.len())
            .expect("the bounded timer list contains no more than 64 entries");
        TimerActionResult {
            result: tau_proto::ToolOutput::new()
                .custom_header("count", matches.to_string())
                .format("timer_id: deadline, recurrence")
                .body(lines.join("\n"))
                .into_cbor()
                .expect("valid timer listing"),
            outcome: TimerActionOutcome::Listed { matches },
        }
    }
}

fn finish_with_error(
    runtime: ManualExtensionRuntime<TimerRuntime>,
    error: tau_client::ClientError,
) -> ClientResult<()> {
    let finish_result = runtime.finish();
    match finish_result {
        Ok(_) => Err(error),
        Err(finish_error) => Err(finish_error),
    }
}

fn read_initial_config(
    runtime: &mut ManualExtensionRuntime<TimerRuntime>,
) -> ClientResult<Option<tau_proto::Configure>> {
    loop {
        match runtime.recv()? {
            ManualRuntimeInput::Message(tau_proto::HarnessOutputMessage::Configure(configure)) => {
                runtime.dispatch_one(tau_proto::HarnessOutputMessage::Configure(
                    configure.clone(),
                ))?;
                return Ok(Some(configure));
            }
            ManualRuntimeInput::Message(tau_proto::HarnessOutputMessage::Disconnect(_))
            | ManualRuntimeInput::InputClosed => return Ok(None),
            _ => {}
        }
    }
}

fn send_startup(
    runtime: &mut ManualExtensionRuntime<TimerRuntime>,
    papercut_enabled: bool,
    papercut_history_enabled: bool,
    version: Option<tau_proto::ProtocolVersion>,
) -> ClientResult<()> {
    let handle = runtime.handle();
    let scope = handle.tool_name_scope()?;
    let timer_tool_name = scope.wire_tool(TIMER_TOOL_NAME)?;
    let read_image_tool_name = scope.wire_tool(READ_IMAGE_TOOL_NAME)?;
    let papercut_tool_name = papercut_enabled
        .then(|| scope.wire_tool(PAPERCUT_TOOL_NAME))
        .transpose()?;
    runtime.state_mut().timer_tool_name = Some(timer_tool_name);
    runtime.state_mut().read_image_tool_name = Some(read_image_tool_name);
    runtime.state_mut().papercut_tool_name = papercut_tool_name;
    if papercut_history_enabled {
        runtime.state_mut().papercut_history_tool_names = [
            (PAPERCUT_LIST_TOOL_NAME, PapercutHistoryAction::List),
            (PAPERCUT_READ_TOOL_NAME, PapercutHistoryAction::Read),
            (PAPERCUT_ARCHIVE_TOOL_NAME, PapercutHistoryAction::Archive),
        ]
        .into_iter()
        .map(|(name, action)| scope.wire_tool(name).map(|wire| (wire, action)))
        .collect::<Result<_, _>>()?;
    }
    runtime.startup_subscribe_split(
        [
            EventSelector::Exact(EventName::SESSION_STARTED),
            EventSelector::Exact(EventName::TOOL_STARTED),
            EventSelector::Exact(EventName::TOOL_RESULT),
            EventSelector::Exact(EventName::PROVIDER_TOOL_RESULT),
            EventSelector::Exact(EventName::TOOL_ERROR),
            EventSelector::Exact(EventName::PROVIDER_TOOL_ERROR),
            EventSelector::Exact(EventName::AGENT_PROMPT_SUBMITTED),
            EventSelector::Exact(EventName::AGENT_PROMPT_STEERED),
            EventSelector::Exact(EventName::AGENT_TIMER_PRESETS_APPLIED),
        ],
        [
            EventSelector::Exact(EventName::TOOL_STARTED),
            EventSelector::Exact(EventName::AGENT_REPLAY_COMPLETE),
            EventSelector::Exact(EventName::AGENT_TIMER_PRESETS_ABANDONED),
            EventSelector::Exact(EventName::AGENT_TIMER_PRESETS_APPLIED),
            EventSelector::Exact(EventName::SESSION_STARTED),
            EventSelector::Exact(EventName::SESSION_SHUTDOWN),
            EventSelector::Exact(EventName::SESSION_AGENT_UNLOADED),
            EventSelector::Exact(EventName::TOOL_CANCELLED),
            EventSelector::Exact(EventName::TOOL_CANCEL_REQUEST),
        ],
    )?;
    for registration in tool_registrations(papercut_enabled, papercut_history_enabled, version) {
        if registration.tool.name.as_str() == read_audio::NAME {
            runtime.state_mut().read_audio_tool_name = Some(scope.wire_tool(read_audio::NAME)?);
        }
        runtime.startup_local_tool(registration)?;
    }
    runtime.startup_ready(Some("utils ready".to_owned()))
}

fn tool_registrations(
    papercut_enabled: bool,
    papercut_history_enabled: bool,
    version: Option<tau_proto::ProtocolVersion>,
) -> Vec<tau_proto::ToolRegistrationDeclared> {
    let mut registrations = vec![timer_registration(), read_image_registration()];
    if papercut_enabled {
        registrations.push(papercut_registration());
    }
    if papercut_history_enabled {
        registrations.extend([
            papercut_history_registration(PAPERCUT_LIST_TOOL_NAME, "List active papercut reports."),
            papercut_history_registration(
                PAPERCUT_READ_TOOL_NAME,
                "Read an active papercut report.",
            ),
            papercut_history_registration(
                PAPERCUT_ARCHIVE_TOOL_NAME,
                "Archive the listed papercut snapshot after reading its reports.",
            ),
        ]);
    }
    if version.is_some_and(|version| {
        version.major == tau_proto::AUDIO_PROTOCOL.major && version >= tau_proto::AUDIO_PROTOCOL
    }) {
        registrations.push(read_audio::registration());
    }
    registrations
}

/// Register one explicitly opted-in active-history operation.
fn papercut_history_registration(
    name: &str,
    description: &str,
) -> tau_proto::ToolRegistrationDeclared {
    tau_proto::ToolRegistrationDeclared {
        tool: ToolSpec {
            exec_signature: Some(
                match name {
                    PAPERCUT_LIST_TOOL_NAME => "() -> str",
                    PAPERCUT_READ_TOOL_NAME => "(*, expected_generation: str, index: int) -> str",
                    PAPERCUT_ARCHIVE_TOOL_NAME => {
                        "(*, expected_generation: str) -> {archived: int, archive: str}"
                    }
                    _ => unreachable!("unknown papercut history operation"),
                }
                .into(),
            ),
            cancellable: false,
            provider_scope: None,
            name: tau_proto::ToolName::new(name),
            model_visible_name: None,
            description: Some(description.to_owned()),
            tool_type: ToolType::Function,
            parameters: Some(
                if name == PAPERCUT_ARCHIVE_TOOL_NAME || name == PAPERCUT_READ_TOOL_NAME {
                    let mut schema = serde_json::json!({
                        "type": "object",
                        "properties": {
                            "expected_generation": {
                                "type": "string",
                                "pattern": "^[0-9a-f]{64}$",
                                "description": "Snapshot generation returned by papercut_list."
                            }
                        },
                        "required": ["expected_generation"],
                        "additionalProperties": false
                    });
                    if name == PAPERCUT_READ_TOOL_NAME {
                        schema["properties"]["index"] = serde_json::json!({
                            "type": "integer", "minimum": 1,
                            "description": "One-based report index from papercut_list."
                        });
                        schema["required"] = serde_json::json!(["expected_generation", "index"]);
                    }
                    schema
                } else {
                    serde_json::json!({
                        "type": "object",
                        "properties": {},
                        "additionalProperties": false
                    })
                },
            ),
            format: None,
            tags: vec![],
            enabled_by_default: false,
            background_support: Some(tau_proto::BackgroundSupport::Never),
            examples: vec![],
        },
        tool_group: Some(tau_proto::ToolGroup {
            name: tau_proto::ToolGroupName::new("papercut_history"),
            prompt_fragment: None,
        }),
        prompt_fragment: None,
    }
}

fn read_image_registration() -> tau_proto::ToolRegistrationDeclared {
    tau_proto::ToolRegistrationDeclared {
        tool: read_image_tool_spec(),
        tool_group: Some(tau_proto::ToolGroup {
            name: tau_proto::ToolGroupName::new("blob"),
            prompt_fragment: None,
        }),
        prompt_fragment: None,
    }
}

fn timer_registration() -> tau_proto::ToolRegistrationDeclared {
    tau_proto::ToolRegistrationDeclared {
        tool: timer_tool_spec(),
        tool_group: Some(tau_proto::ToolGroup {
            name: tau_proto::ToolGroupName::new("timer"),
            prompt_fragment: None,
        }),
        prompt_fragment: Some(tau_proto::PromptFragment::new(
            "timer",
            tau_proto::PromptPriority::new(0),
            "Do not use timers to wait for or poll tools or commands; completion is delivered automatically. Use timers only for genuine external elapsed-time waits or wakeups.",
        )),
    }
}

fn papercut_registration() -> tau_proto::ToolRegistrationDeclared {
    tau_proto::ToolRegistrationDeclared {
        tool: papercut_tool_spec(),
        tool_group: Some(tau_proto::ToolGroup {
            name: tau_proto::ToolGroupName::new("papercut"),
            prompt_fragment: None,
        }),
        prompt_fragment: Some(tau_proto::PromptFragment::new(
            "papercut",
            tau_proto::PromptPriority::new(0),
            PAPERCUT_MODEL_GUIDANCE,
        )),
    }
}

fn handle_delivery(
    runtime: &mut ManualExtensionRuntime<TimerRuntime>,
    message: tau_proto::HarnessOutputMessage,
) -> ClientResult<()> {
    let tau_proto::HarnessOutputMessage::Deliver(delivery) = message else {
        return Ok(());
    };
    if let Event::SessionStarted(event) = delivery.event.as_ref() {
        match runtime.state().bound_session_id.as_ref() {
            Some(current) if current != &event.session_id => {
                return Err(tau_client::ClientError::handler(format!(
                    "immutable session mismatch: expected `{current}`, received `{}`",
                    event.session_id
                )));
            }
            Some(_) => {}
            None => {
                runtime.state_mut().clear_session_state();
                runtime.state_mut().bound_session_id = Some(event.session_id.clone());
                runtime.state_mut().session_active = true;
                runtime
                    .state_mut()
                    .blob_images
                    .as_mut()
                    .expect("production image manager")
                    .bind_session(event.session_id.clone());
            }
        }
        return Ok(());
    }
    if let Event::AgentTimerPresetsAbandoned(abandoned) = delivery.event.as_ref() {
        if !delivery.replay
            && runtime.state().bound_session_id.as_ref() == Some(&abandoned.session_id)
            && runtime.state().awaiting_presets.as_ref() == Some(&abandoned.agent_id)
        {
            let handle = runtime.handle();
            runtime
                .state_mut()
                .finish_timer_install(&abandoned.agent_id, handle)?;
        }
        return Ok(());
    }
    if let Event::AgentTimerPresetsApplied(applied) = delivery.event.as_ref() {
        let waiting = runtime.state().awaiting_presets.as_ref() == Some(&applied.agent_id);
        if !runtime.state().owns_presets()
            || runtime.state().bound_session_id.as_ref() != Some(&applied.session_id)
            || (!delivery.replay
                && !waiting
                && !runtime
                    .state()
                    .replay_complete_agents
                    .contains(&applied.agent_id))
        {
            return Ok(());
        }
        runtime.state_mut().apply_presets(applied);
        if !delivery.replay {
            if waiting {
                let handle = runtime.handle();
                runtime
                    .state_mut()
                    .finish_timer_install(&applied.agent_id, handle)?;
            } else {
                runtime
                    .state_mut()
                    .sync_timer_indicators_for(HashSet::from([applied.agent_id.clone()]))?;
            }
        }
        return Ok(());
    }
    if delivery.replay {
        match delivery.event.as_ref() {
            Event::ToolStarted(started) => runtime
                .state_mut()
                .handle_started_replay(started, delivery.recorded_at),
            Event::ToolResult(result) | Event::ProviderToolResult(result) => {
                runtime.state_mut().handle_result_replay(result)
            }
            Event::ToolError(error) | Event::ProviderToolError(error) => {
                runtime.state_mut().handle_error_replay(&error.call_id);
            }
            Event::AgentPromptSubmitted(prompt) => runtime
                .state_mut()
                .handle_prompt_replay(prompt, delivery.recorded_at),
            Event::AgentPromptSteered(prompt) => {
                let submitted = submitted_prompt_from_steered(prompt);
                runtime
                    .state_mut()
                    .handle_prompt_replay(&submitted, delivery.recorded_at);
            }
            _ => {}
        }
        return Ok(());
    }

    match delivery.event.as_ref() {
        Event::ToolStarted(_) if delivery.tool_start_observer => return Ok(()),
        Event::ToolStarted(invoke) if runtime.state().is_timer_tool(&invoke.tool_name) => {
            // Anchor scheduling to the same start as replay even if delivery
            // waited.
            let started_at = delivery.recorded_at.unwrap_or_else(UnixMicros::now);
            if runtime.state().awaiting_presets.as_ref() == Some(&invoke.agent_id) {
                runtime
                    .state_mut()
                    .held_timer_calls
                    .push((invoke.clone(), started_at));
                return Ok(());
            }
            let handle = runtime.handle();
            report_timer_tool(runtime.state_mut(), handle, invoke, started_at)?;
        }
        Event::ToolStarted(invoke) if runtime.state().is_papercut_tool(&invoke.tool_name) => {
            report_papercut_tool(runtime.state(), runtime.handle(), invoke)?;
        }
        Event::ToolStarted(invoke)
            if runtime
                .state()
                .papercut_history_action(&invoke.tool_name)
                .is_some() =>
        {
            let action = runtime
                .state()
                .papercut_history_action(&invoke.tool_name)
                .expect("matched history tool");
            report_papercut_history_tool(runtime.state(), runtime.handle(), invoke, action)?;
        }
        Event::ToolStarted(invoke)
            if runtime.state().read_audio_tool_name.as_ref() == Some(&invoke.tool_name) =>
        {
            if let Some(media) = runtime.state_mut().blob_images.as_mut() {
                media.start_audio(invoke.clone());
            }
        }
        Event::ToolStarted(invoke) if runtime.state().is_read_image_tool(&invoke.tool_name) => {
            if let Some(images) = runtime.state_mut().blob_images.as_mut() {
                images.start(invoke.clone());
            }
        }
        Event::ToolCancelled(cancelled) => {
            runtime
                .state_mut()
                .held_timer_calls
                .retain(|(invoke, _)| invoke.call_id != cancelled.call_id);
            if let Some(images) = runtime.state_mut().blob_images.as_mut() {
                images.cancel(cancelled);
            }
        }
        Event::ToolCancelRequest(request) => {
            if let Some(images) = runtime.state_mut().blob_images.as_mut() {
                images.cancel_request(request);
            }
        }
        Event::AgentReplayComplete(event) => runtime.state_mut().complete_agent_replay(event)?,
        Event::SessionShutdown(shutdown) => {
            if runtime.state().bound_session_id.as_ref() != Some(&shutdown.session_id) {
                return Err(tau_client::ClientError::handler(
                    "session shutdown does not match immutable binding",
                ));
            }
            runtime.state_mut().clear_session_state();
            if let Some(images) = runtime.state_mut().blob_images.as_mut() {
                images.shutdown_session();
            }
        }
        Event::SessionAgentUnloaded(event) => {
            runtime.state_mut().unload_agent(&event.agent_id);
        }
        _ => {}
    }
    Ok(())
}

/// Project a steered prompt into the submitted shape consumed by timer replay.
fn submitted_prompt_from_steered(prompt: &tau_proto::AgentPromptSteered) -> AgentPromptSubmitted {
    AgentPromptSubmitted {
        internal_content: prompt.internal_content.clone(),
        delayed: prompt.delayed,
        inference_activation: false,
        agent_id: prompt.agent_id.clone(),
        text: prompt.text.clone(),
        trusted_internal_spans: Vec::new(),
        message_class: prompt.message_class,
        internal_kind: None,
        originator: tau_proto::PromptOriginator::User,
        submission_source: prompt.submission_source.clone(),
        display_name: None,
        ctx_id: prompt.ctx_id.clone(),
    }
}

fn report_timer_tool(
    state: &mut TimerRuntime,
    handle: ClientHandle,
    invoke: &ToolStarted,
    started_at: UnixMicros,
) -> ClientResult<()> {
    let result = state.handle_live_tool(invoke, started_at);
    match result {
        Ok(completion) => handle.report_tool_result(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: invoke.call_id.clone(),
            tool_name: invoke.tool_name.clone(),
            tool_type: ToolType::Function,
            result: completion.result,
            provider_content: Vec::new(),
            kind: ToolResultKind::Final,
            display: Some(completion.display),
            originator: invoke.originator.clone(),
        }),
        Err(message) => {
            let args = timer_display_args(&invoke.arguments, invoke.call_id.as_str());
            // Only recognized actions produce display arguments. The model
            // diagnostic for an unknown action includes the raw input.
            let label = if args.is_empty() {
                "invalid timer action"
            } else {
                message.lines().next().unwrap_or_default()
            };
            let display = error_display(args, label);
            handle.report_tool_error(ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id: invoke.call_id.clone(),
                tool_name: invoke.tool_name.clone(),
                tool_type: ToolType::Function,
                message: "timer-failed".to_owned(),
                details: Some(
                    tau_proto::ToolOutput::new()
                        .body(message)
                        .into_cbor()
                        .expect("valid timer diagnostic"),
                ),
                display: Some(display),
                originator: invoke.originator.clone(),
            })
        }
    }
}

fn report_papercut_tool(
    state: &TimerRuntime,
    handle: ClientHandle,
    invoke: &ToolStarted,
) -> ClientResult<()> {
    handle.report_tool_result(papercut_terminal(state, invoke, UnixMicros::now()))
}

/// Preserve the best-effort model receipt while reporting the actual UI
/// outcome.
fn papercut_terminal(state: &TimerRuntime, invoke: &ToolStarted, now: UnixMicros) -> ToolResult {
    let mut display = ok_display(String::new());
    let outcome = parse_papercut_report(&invoke.arguments).and_then(|report| {
        display.stats.bytes = Some(report.len() as u64);
        state.store_papercut(invoke, now, report)
    });
    let result = match outcome {
        Ok(()) => result_fields(Vec::new()),
        Err(reason) => {
            display.status = ToolUseStatus::Warning;
            display.status_text = "not recorded".to_owned();
            papercut_not_recorded(&reason)
        }
    };
    ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: invoke.call_id.clone(),
        tool_name: invoke.tool_name.clone(),
        tool_type: ToolType::Function,
        result,
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: Some(display),
        originator: invoke.originator.clone(),
    }
}

/// Terminalize one live history call, retaining storage errors as tool errors.
fn report_papercut_history_tool(
    state: &TimerRuntime,
    handle: ClientHandle,
    invoke: &ToolStarted,
    action: PapercutHistoryAction,
) -> ClientResult<()> {
    handle.report_tool_terminal(papercut_history_terminal(state, invoke, action))
}

/// Require the caller's read generation before issuing any archive storage RPC.
fn papercut_history_arguments(
    action: PapercutHistoryAction,
    arguments: &CborValue,
) -> Result<(Option<&str>, Option<usize>), String> {
    let CborValue::Map(arguments) = arguments else {
        return Err("papercut history arguments must be an object".to_owned());
    };
    if matches!(action, PapercutHistoryAction::List) {
        return if arguments.is_empty() {
            Ok((None, None))
        } else {
            Err("papercut list accepts no arguments".to_owned())
        };
    }
    let mut generation = None;
    let mut index = None;
    for (key, value) in arguments {
        match (key, value) {
            (CborValue::Text(key), CborValue::Text(value))
                if key == "expected_generation"
                    && generation.is_none()
                    && value.len() == 64
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
            {
                generation = Some(value.as_str())
            }
            (CborValue::Text(key), CborValue::Integer(value))
                if key == "index"
                    && index.is_none()
                    && matches!(action, PapercutHistoryAction::Read) =>
            {
                index = Some(
                    usize::try_from(*value)
                        .ok()
                        .filter(|index| *index > 0)
                        .ok_or_else(|| "papercut index must be a positive integer".to_owned())?,
                )
            }
            _ => return Err("invalid papercut history arguments".to_owned()),
        }
    }
    if generation.is_none() || (matches!(action, PapercutHistoryAction::Read) && index.is_none()) {
        return Err("papercut read requires index and expected_generation; archive requires expected_generation".to_owned());
    }
    Ok((generation, index))
}

/// Select a bounded terminal before sending anything through the writer.
fn papercut_history_terminal(
    state: &TimerRuntime,
    invoke: &ToolStarted,
    action: PapercutHistoryAction,
) -> tau_client::ToolTerminalOutcome {
    let args = papercut_history_arguments(action, &invoke.arguments)
        .ok()
        .and_then(|(_, index)| index)
        .map_or_else(String::new, |index| format!("#{index}"));
    match state.run_papercut_history(action, &invoke.arguments) {
        Ok(PapercutHistoryResult { output, stats }) => {
            let mut display = ok_display(args.clone());
            display.stats = stats;
            let result = ToolResult {
                captured_output: None,
                presentation: Default::default(),
                call_id: invoke.call_id.clone(),
                tool_name: invoke.tool_name.clone(),
                tool_type: ToolType::Function,
                result: output,
                provider_content: Vec::new(),
                kind: ToolResultKind::Final,
                display: Some(display),
                originator: invoke.originator.clone(),
            };
            if papercut_history_result_fits(&result) {
                result.into()
            } else {
                papercut_history_error(
                    invoke,
                    args,
                    "active papercut history exceeds the tool result limit; ask an authorized operator to review it".to_owned(),
                )
                .into()
            }
        }
        Err(message) => papercut_history_error(invoke, args, message).into(),
    }
}

/// Measure the exact transient result frame, including its routed metadata and
/// CBOR escaping, before the client writer could reject an oversized result.
fn papercut_history_result_fits(result: &ToolResult) -> bool {
    let frame = HarnessInputMessage::emit_transient(Event::ToolResultReported(result.clone()));
    tau_client::encoded_outbound_frame_bytes(&frame)
        .is_ok_and(|size| size <= tau_client::MAX_OUTBOUND_FRAME_BYTES)
}

/// Construct a compact failure for ordinary terminal reporting.
fn papercut_history_error(invoke: &ToolStarted, args: String, message: String) -> ToolError {
    ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: invoke.call_id.clone(),
        tool_name: invoke.tool_name.clone(),
        tool_type: ToolType::Function,
        message: "papercut-history-failed".to_owned(),
        details: Some(
            tau_proto::ToolOutput::new()
                .body(message)
                .into_cbor()
                .expect("valid papercut history diagnostic"),
        ),
        display: Some(error_display(args, "")),
        originator: invoke.originator.clone(),
    }
}

fn timer_display_args(arguments: &CborValue, call_id: &str) -> String {
    match parse_action(arguments, call_id) {
        Ok(action) => timer_action_display_args(&action),
        Err(_) => fallback_timer_display_args(arguments),
    }
}

fn timer_action_display_args(action: &TimerAction) -> String {
    match action {
        TimerAction::Schedule(args) => {
            schedule_display_args(Some(args.timer_id.as_str()), &args.timing)
        }
        TimerAction::Cancel { timer_id } => format!("cancel {timer_id}"),
        TimerAction::List => "list".to_owned(),
    }
}

fn timer_success_display(args: String, outcome: TimerActionOutcome) -> ToolUseState {
    let mut display = ok_display(args);
    match outcome {
        TimerActionOutcome::NoAdditionalContext => {}
        TimerActionOutcome::NotActive => display.info_chips.push("not active".to_owned()),
        TimerActionOutcome::Listed { matches } => {
            display.stats = ToolUseStats {
                matches: Some(matches),
                ..Default::default()
            };
        }
    }
    display
}

fn fallback_timer_display_args(arguments: &CborValue) -> String {
    let Some(action) = tau_proto::cbor_text_field(arguments, "action") else {
        return String::new();
    };
    match action.as_str() {
        "schedule" => fallback_schedule_display_args(arguments),
        "cancel" => sanitized_display_timer_id(arguments)
            .map(|timer_id| format!("cancel {timer_id}"))
            .unwrap_or_else(|| "cancel".to_owned()),
        "list" => "list".to_owned(),
        _ => String::new(),
    }
}

fn schedule_display_args(timer_id: Option<&str>, timing: &ScheduleTiming) -> String {
    let mut parts = vec!["schedule".to_owned()];
    if let Some(timer_id) = timer_id {
        parts.push(timer_id.to_owned());
    }
    match timing {
        ScheduleTiming::Relative {
            delay_seconds,
            interval_seconds,
        } => {
            parts.push(format!("in {}", format_seconds(*delay_seconds)));
            if let Some(interval) = interval_seconds {
                parts.push(format!("every {}", format_seconds(*interval)));
            }
        }
        ScheduleTiming::WallClock(schedule) => {
            parts.push(schedule.display_recurrence());
            parts.push(if schedule.is_utc() {
                "UTC".to_owned()
            } else {
                "local".to_owned()
            });
        }
    }
    parts.join(" ")
}

/// Summarize only validated timing fragments from malformed schedule arguments.
fn fallback_schedule_display_args(arguments: &CborValue) -> String {
    let timer_id = sanitized_display_timer_id(arguments);
    if let Ok(Some(schedule)) = parse_clock_schedule(arguments) {
        return schedule_display_args(timer_id.as_deref(), &ScheduleTiming::WallClock(schedule));
    }
    let mut parts = vec!["schedule".to_owned()];
    if let Some(timer_id) = timer_id {
        parts.push(timer_id);
    }
    if let Some(delay) = display_seconds_field(arguments, "delay_seconds") {
        parts.push(format!("in {}", format_seconds(delay)));
    }
    if let Some(interval) = display_seconds_field(arguments, "interval_seconds") {
        parts.push(format!("every {}", format_seconds(interval)));
    }
    parts.join(" ")
}

fn sanitized_display_timer_id(arguments: &CborValue) -> Option<String> {
    let timer_id = tau_proto::cbor_text_field(arguments, "timer_id")?;
    validate_timer_id(&timer_id).ok()
}

fn display_seconds_field(arguments: &CborValue, key: &str) -> Option<u64> {
    let raw = tau_proto::cbor_int_field(arguments, key)?;
    let seconds = u64::try_from(raw).ok()?;
    (seconds <= MAX_DELAY_SECONDS).then_some(seconds)
}

fn format_seconds(seconds: u64) -> String {
    if seconds != 0 && seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds != 0 && seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

/// Build a utility row with the shared [tool status line
/// guidelines](ToolUseState#tool-status-line-guidelines) for success.
fn ok_display(args: String) -> ToolUseState {
    ToolUseState {
        args,
        status: ToolUseStatus::Success,
        status_text: "ok".to_owned(),
        ..Default::default()
    }
}

fn error_display(args: String, label: &str) -> ToolUseState {
    ToolUseState {
        args,
        status: ToolUseStatus::Error,
        status_text: label.to_owned(),
        ..Default::default()
    }
}

fn timer_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: Some(format!("(*, action: 'schedule' | 'cancel' | 'list', timer_id: str = ..., delay_seconds: int = ..., interval_seconds: int = ..., daily_time: str = ..., cron: str = ..., weekday: str = ..., utc: bool = ..., message: str = ...) -> str | {{}} | {{timer_id: str}} | {{removed: bool}}. Schedule requires message; delay_seconds >= {MIN_DELAY_SECONDS}, interval_seconds >= {MIN_INTERVAL_SECONDS}. Cancel requires only timer_id; list takes no other arguments.")),
        cancellable: false,
        provider_scope: None,
        name: tau_proto::ToolName::new(TIMER_TOOL_NAME),
        model_visible_name: None,
        description: Some("Manage timer reminders. Schedule requires message and uses delay_seconds for a one-shot, interval_seconds for fixed recurrence, daily_time for a daily or weekly wall-clock schedule, or cron for a five-field crontab schedule. Cancel requires timer_id and reports whether it removed an active timer. List takes no other arguments. Timers wake the agent with internal prompts.".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["schedule", "cancel", "list"]},
                "timer_id": {"type": "string", "maxLength": MAX_TIMER_ID_BYTES, "pattern": "^[A-Za-z0-9_-]{1,64}$", "description": "Path-safe id. Required for cancel; optional for schedule; not allowed for list."},
                "delay_seconds": {"type": "integer", "minimum": MIN_DELAY_SECONDS, "maximum": MAX_DELAY_SECONDS, "description": "Initial delay before the first relative firing. Required for a one-shot; defaults to interval_seconds for fixed recurrence."},
                "interval_seconds": {"type": "integer", "minimum": MIN_INTERVAL_SECONDS, "maximum": MAX_DELAY_SECONDS, "description": "Fixed recurrence, also used as the initial delay unless delay_seconds is provided."},
                "daily_time": {"type": "string", "pattern": "^([01][0-9]|2[0-3]):[0-5][0-9]$", "description": "Daily wall-clock time in exact HH:MM format. Mutually exclusive with delay_seconds and interval_seconds."},
                "cron": {"type": "string", "description": "Five crontab fields: minute hour day-of-month month day-of-week. Supports stars, lists, ascending ranges, and steps on stars and ranges. Example: '0 9,17 * * mon-fri'. Mutually exclusive with daily_time, weekday, and relative schedules."},
                "weekday": {"type": "string", "enum": ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"], "description": "With daily_time, fire weekly on this weekday instead of every day."},
                "utc": {"type": "boolean", "description": "With daily_time or cron, use UTC instead of the host local timezone."},
                // Keep the byte limit in runtime validation: JSON Schema
                // maxLength counts characters, and large values also produce
                // grammar repetitions that llama.cpp refuses to parse.
                "message": {"type": "string", "description": format!("Required reminder text for schedule; maximum {MAX_MESSAGE_BYTES} bytes.")}
            },
            "required": ["action"],
            "additionalProperties": false
        })),
        format: None,
        tags: vec![tau_proto::ToolTag::new(
            tau_proto::TURN_MANIPULATOR_TOOL_TAG,
        )],
        enabled_by_default: true,
        background_support: None,
        examples: vec![],
    }
}

fn papercut_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: Some(
            "(*, report: str) -> {} | {status: 'not recorded', reason: str}".into(),
        ),
        cancellable: false,
        provider_scope: None,
        name: tau_proto::ToolName::new(PAPERCUT_TOOL_NAME),
        model_visible_name: None,
        description: Some("Append a report to the local papercut log.".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({
            "type": "object",
            "properties": {
                "report": {
                    "type": "string",
                    "maxLength": MAX_PAPERCUT_REPORT_CHARS,
                    "description": format!("Concise report text; required, non-empty, and at most {MAX_PAPERCUT_REPORT_CHARS} Unicode scalars or {MAX_PAPERCUT_REPORT_BYTES} bytes.")
                }
            },
            "required": ["report"],
            "additionalProperties": false
        })),
        format: None,
        tags: vec![tau_proto::ToolTag::new(
            tau_proto::TURN_MANIPULATOR_TOOL_TAG,
        )],
        enabled_by_default: true,
        background_support: None,
        examples: vec![],
    }
}

fn read_image_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: None,
        cancellable: true,
        provider_scope: None,
        name: tau_proto::ToolName::new(READ_IMAGE_TOOL_NAME),
        model_visible_name: Some(tau_proto::ToolName::new("view_image")),
        description: Some("Read one blob key for visual inspection. Result size is the delivered raster; source_size, when present, is the full EXIF-oriented source before cropping or resizing.".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "pattern": tau_proto::BLOB_ARGUMENT_PATTERN,
                    "description": "24-lowercase-hex-digit blob key for one PNG, JPEG, or WebP image. Also accepts tau-blob:KEY or <tau-blob:KEY>."
                },
                "mode": {
                    "type": "string",
                    "enum": ["high", "overview"],
                    "default": "high",
                    "description": "`high` (the default) preserves the high fidelity. `overview` for very coarse inspection."
                },
                "region": {
                    "type": "object",
                    "description": "Optional crop in full-source pixels after EXIF orientation and before resizing. Uses a top-left origin and half-open extents.",
                    "properties": {
                        "x": {"type": "integer", "minimum": 0, "maximum": u32::MAX},
                        "y": {"type": "integer", "minimum": 0, "maximum": u32::MAX},
                        "width": {"type": "integer", "minimum": 1, "maximum": u32::MAX},
                        "height": {"type": "integer", "minimum": 1, "maximum": u32::MAX}
                    },
                    "required": ["x", "y", "width", "height"],
                    "additionalProperties": false
                }
            },
            "required": ["key"],
            "additionalProperties": false
        })),
        format: None,
        tags: vec![
            tau_proto::ToolTag::new("blob:read:image"),
            tau_proto::ToolTag::new("provider-content:image"),
            tau_proto::ToolTag::new(tau_proto::TURN_DATA_FETCH_TOOL_TAG),
        ],
        enabled_by_default: true,
        background_support: Some(tau_proto::BackgroundSupport::Never),
        examples: vec![],
    }
}

fn parse_papercut_report(value: &CborValue) -> Result<String, String> {
    let report = tau_proto::cbor_text_field(value, "report")
        .ok_or_else(|| "report is required".to_owned())?;
    let char_count = report.chars().count();
    if report.trim().is_empty() {
        return Err("report must not be empty".to_owned());
    }
    if MAX_PAPERCUT_REPORT_CHARS < char_count || MAX_PAPERCUT_REPORT_BYTES < report.len() {
        return Err(format!(
            "report must contain at most {MAX_PAPERCUT_REPORT_CHARS} Unicode scalars and {MAX_PAPERCUT_REPORT_BYTES} bytes"
        ));
    }
    Ok(report)
}

fn papercut_not_recorded(reason: &str) -> CborValue {
    result_fields(vec![
        ("status", text_result("not recorded".to_owned())),
        ("reason", text_result(reason.to_owned())),
    ])
}

fn parse_clock_schedule(value: &CborValue) -> Result<Option<WallClockSchedule>, String> {
    let daily = tau_proto::cbor_field(value, "daily_time");
    let cron = tau_proto::cbor_field(value, "cron");
    let weekday = tau_proto::cbor_field(value, "weekday");
    if daily.is_none() && cron.is_none() {
        if weekday.is_some() {
            return Err("weekday requires daily_time".to_owned());
        }
        if tau_proto::cbor_field(value, "utc").is_some() {
            return Err("utc requires daily_time or cron".to_owned());
        }
        return Ok(None);
    }
    if tau_proto::cbor_field(value, "delay_seconds").is_some()
        || tau_proto::cbor_field(value, "interval_seconds").is_some()
    {
        let mode = if cron.is_some() { "cron" } else { "daily_time" };
        return Err(format!(
            "{mode} is mutually exclusive with delay_seconds and interval_seconds"
        ));
    }
    let zone = match tau_proto::cbor_field(value, "utc") {
        Some(CborValue::Bool(true)) => WallClockZone::Utc,
        None | Some(CborValue::Bool(false)) => WallClockZone::Local,
        Some(_) => return Err("utc must be a boolean".to_owned()),
    };
    if let Some(cron) = cron {
        if daily.is_some() || weekday.is_some() {
            return Err("cron cannot be combined with daily_time or weekday".to_owned());
        }
        let CborValue::Text(cron) = cron else {
            return Err("cron must be a string".to_owned());
        };
        return Ok(Some(WallClockSchedule::Cron(CronSchedule::parse(
            cron, zone,
        )?)));
    }
    let Some(CborValue::Text(time)) = daily else {
        return Err("daily_time must be a string".to_owned());
    };
    let schedule = DailySchedule::parse(time, zone)?;
    let schedule = match weekday {
        None => schedule,
        Some(CborValue::Text(day)) => schedule.on_weekday(day)?,
        Some(_) => return Err("weekday must be a string".to_owned()),
    };
    Ok(Some(WallClockSchedule::Daily(schedule)))
}

fn parse_action(value: &CborValue, call_id: &str) -> Result<TimerAction, String> {
    let action = tau_proto::cbor_text_field(value, "action")
        .ok_or_else(|| "timer action is required".to_owned())?;
    match action.as_str() {
        "schedule" => {
            let timer_id = match tau_proto::cbor_text_field(value, "timer_id") {
                Some(id) => validate_timer_id(&id)?,
                None => generated_timer_id(call_id),
            };
            let timing = if let Some(schedule) = parse_clock_schedule(value)? {
                ScheduleTiming::WallClock(schedule)
            } else {
                let delay_seconds = tau_proto::cbor_field(value, "delay_seconds")
                    .map(|_| {
                        bounded_seconds(
                            value,
                            "delay_seconds",
                            MIN_DELAY_SECONDS,
                            MAX_DELAY_SECONDS,
                        )
                    })
                    .transpose()?;
                let interval_seconds = match tau_proto::cbor_field(value, "interval_seconds") {
                    Some(CborValue::Integer(_)) => Some(bounded_seconds(
                        value,
                        "interval_seconds",
                        MIN_INTERVAL_SECONDS,
                        MAX_DELAY_SECONDS,
                    )?),
                    Some(_) if delay_seconds.is_none() => {
                        return Err("interval_seconds must be a positive integer".to_owned());
                    }
                    // Preserve replay of prior explicit-delay calls with an
                    // ignored interval.
                    _ => None,
                };
                let delay_seconds = delay_seconds
                    .or(interval_seconds)
                    .ok_or_else(|| "delay_seconds is required".to_owned())?;
                ScheduleTiming::Relative {
                    delay_seconds,
                    interval_seconds,
                }
            };
            let message = tau_proto::cbor_text_field(value, "message")
                .ok_or_else(|| "message is required for schedule".to_owned())?;
            if message.is_empty() || message.len() > MAX_MESSAGE_BYTES {
                return Err(format!("message must be 1..={MAX_MESSAGE_BYTES} bytes"));
            }
            Ok(TimerAction::Schedule(ScheduleArgs {
                timer_id,
                timing,
                message,
            }))
        }
        "cancel" => {
            let id = tau_proto::cbor_text_field(value, "timer_id")
                .ok_or_else(|| "timer_id is required for cancel".to_owned())?;
            Ok(TimerAction::Cancel {
                timer_id: validate_timer_id(&id)?,
            })
        }
        "list" => Ok(TimerAction::List),
        other => Err(format!("unsupported timer action `{other}`")),
    }
}

/// Check arguments previously ignored by list and cancel. Replay deliberately
/// skips this check so historical successful cancels still remove their timer.
fn validate_live_action_fields(action: &TimerAction, value: &CborValue) -> Result<(), String> {
    let action_name = match action {
        TimerAction::Schedule(_) => return Ok(()),
        TimerAction::Cancel { .. } => "cancel",
        TimerAction::List => "list",
    };
    let CborValue::Map(entries) = value else {
        return Err("timer arguments must be a map".to_owned());
    };
    for (key, _) in entries {
        match key {
            CborValue::Text(key) if key == "action" => {}
            CborValue::Text(key) if key == "timer_id" && action_name == "cancel" => {}
            CborValue::Text(key)
                if matches!(
                    key.as_str(),
                    "timer_id"
                        | "delay_seconds"
                        | "interval_seconds"
                        | "daily_time"
                        | "cron"
                        | "weekday"
                        | "utc"
                        | "message"
                ) =>
            {
                return Err(format!("{key} is not used by {action_name}"));
            }
            _ => return Err(format!("unexpected argument for {action_name}")),
        }
    }
    Ok(())
}

fn bounded_seconds(value: &CborValue, key: &str, min: u64, max: u64) -> Result<u64, String> {
    let raw = tau_proto::cbor_int_field(value, key).ok_or_else(|| format!("{key} is required"))?;
    let seconds = u64::try_from(raw).map_err(|_| format!("{key} must be a positive integer"))?;
    if !(min..=max).contains(&seconds) {
        return Err(format!("{key} must be between {min} and {max}"));
    }
    Ok(seconds)
}

fn validate_timer_id(id: &str) -> Result<String, String> {
    if id.is_empty() || id.len() > MAX_TIMER_ID_BYTES {
        return Err(format!("timer_id must be 1..={MAX_TIMER_ID_BYTES} bytes"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("timer_id must contain only ASCII letters, digits, '_' or '-'".to_owned());
    }
    Ok(id.to_owned())
}

fn generated_timer_id(call_id: &str) -> String {
    let mut id = String::new();
    for b in call_id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            id.push(char::from(b));
        } else {
            id.push('-');
        }
        if id.len() >= MAX_TIMER_ID_BYTES {
            break;
        }
    }
    id
}

fn text_result(text: String) -> CborValue {
    CborValue::Text(text)
}

/// Build arbitrary tool-specific data, not an implicit presentation record.
fn result_fields(fields: Vec<(&str, CborValue)>) -> CborValue {
    CborValue::Map(
        fields
            .into_iter()
            .map(|(name, value)| (CborValue::Text(name.to_owned()), value))
            .collect(),
    )
}

fn add_seconds(base: UnixMicros, seconds: u64) -> UnixMicros {
    let add = seconds.saturating_mul(1_000_000);
    UnixMicros::new(base.get().saturating_add(add))
}

fn duration_until(deadline: UnixMicros, now: UnixMicros) -> Duration {
    if deadline <= now {
        Duration::ZERO
    } else {
        Duration::from_micros(deadline.get() - now.get())
    }
}

fn missed_intervals(next_fire_at: UnixMicros, now: UnixMicros, interval_seconds: u64) -> u64 {
    if now <= next_fire_at {
        return 1;
    }
    let overdue_micros = now.get() - next_fire_at.get();
    overdue_micros / interval_seconds.saturating_mul(1_000_000) + 1
}
