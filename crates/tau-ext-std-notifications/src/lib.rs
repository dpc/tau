//! Bridge provider prompt-start / response-finish events into iTerm2-style
//! OSC 1337 `SetUserVar` notifications, mirroring the dpc-personal
//! `notification-sounds.ts` and `user-text-notification.sh` Pi
//! extensions.
//!
//! Tau's built-in config disables all hooks. Users can configure hook actions
//! for:
//! - `agent.prompt_submitted`
//! - final `provider.response_finished` (only when `stop_reason` does not
//!   request tools or continuation and no backgrounded tools for the triggering
//!   agent remain active)
//! - idle deadlines after a final response
//!
//! A per-agent idle timer resets on that agent's user-originated
//! `agent.prompt_submitted`, and on matching user-originated
//! `provider.prompt_submitted` when the prompt owner is known. Unowned provider
//! prompt submissions are ignored because clearing all idle state would let one
//! agent prompt perturb another. Pending idle hooks that are still waiting for
//! their idle deadline are extended by
//! `ui.prompt_draft` typing pings.
//!
//! The downstream tooling (typically a terminal multiplexer status
//! line or a `user-notification.sh` consumer wired to a sound file)
//! is what actually plays the sounds / pops the desktop notification;
//! this extension just publishes the user-var change so a UI further
//! up the stack can forward it to the terminal.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tau_client::{
    ClientError, ClientHandle, DispatchOutcome, ExtensionBuilder, ManualExtensionRuntime,
    ManualRuntimeInput, RawConfigureContext, RawEventContext, TauExtension, TauExtensionRunner,
};
use tau_proto::{
    Event, EventSelector, HarnessOutputMessage, Osc1337SetUserVar, StartAgentRequest, TermBell,
};

mod agent_turn_state;

use agent_turn_state::AgentTurnState;

/// `tracing` target for events emitted from this extension. Matches
/// the convention described in [`tau_client`]: a short identifier
/// the user can name in `TAU_LOG=std-notifications=trace`.
pub const LOG_TARGET: &str = "std-notifications";

/// User-var name for sound notifications (matches `user-notification.sh`).
pub const SOUND_VAR_NAME: &str = "user-notification";

/// User-var name for text/desktop notifications (matches
/// `user-text-notification.sh`).
pub const TEXT_VAR_NAME: &str = "user-text-notification";

/// Sound key emitted when the user submits a prompt.
pub const VALUE_AGENT_START: &str = "protoss-probe-ack";

/// Sound key emitted at the end of an outer agent turn.
pub const VALUE_AGENT_END: &str = "protoss-upgrade-complete";

/// Default idle window before the extension nudges the user via a
/// text notification, in seconds. Override with an `agent_idle` hook's
/// `delay_seconds` field in `harness.yaml`.
pub const DEFAULT_IDLE_SECONDS: u64 = 60;

/// How long to wait for the agent to summarize the conversation
/// before falling back to the static idle text. Once the idle window
/// has elapsed we want to actually notify the user soon, even if the
/// provider is wedged or the model is unreachable.
pub const SUMMARY_TIMEOUT_SECONDS: u64 = 10;

/// Maximum OSC 1337 user-variable name length accepted by this extension.
///
/// The terminal UI also validates and skips invalid names as defense in depth,
/// but notification keys are intentionally validated before emission so
/// configuration errors fail closed and runtime-invalid template output is
/// dropped before it reaches the UI.
const MAX_OSC1337_NAME_LEN: usize = 128;

/// Maximum rendered OSC user-variable value bytes emitted by this extension.
const MAX_OSC1337_VALUE_LEN: usize = 64 * 1024;

/// Maximum rendered command argv element bytes accepted by this extension.
const MAX_COMMAND_ARG_LEN: usize = 16 * 1024;

/// Instruction sent to the agent as a side prompt when the idle
/// timer fires. Mirrors the prompt Pi's `idle-notification.ts` uses,
/// adapted for our harness-mediated query path.
const SUMMARY_INSTRUCTION: &str = "Summarize in one short sentence: what \
is the last thing you did or what do you need from the user now? Keep it \
under 200 characters. Output only the summary, nothing else.";

/// Maximum captured user prompt or assistant response bytes copied into the
/// side-query instruction for idle summaries.
const SUMMARY_CONTEXT_LIMIT_BYTES: usize = 4 * 1024;

/// Maximum summary text bytes exposed as `turn.agent_summary`.
const SUMMARY_TEXT_LIMIT_BYTES: usize = 1024;

/// Returns the system hostname via `gethostname(2)`. Falls back to
/// `"host"` if the syscall fails or the bytes aren't UTF-8.
fn hostname() -> String {
    let mut buf = [0_u8; 256];
    #[allow(unsafe_code)]
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return "host".to_owned();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..len])
        .ok()
        .map(str::to_owned)
        .unwrap_or_else(|| "host".to_owned())
}

fn cwd_parts() -> (String, String) {
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd_short = cwd
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| cwd.to_string_lossy().into_owned());
    let cwd_short = if cwd_short.is_empty() {
        cwd.to_string_lossy().into_owned()
    } else {
        cwd_short
    };
    (cwd.to_string_lossy().into_owned(), cwd_short)
}

fn template_context<'a>(
    hook: NotificationHook,
    agent_id: &'a tau_proto::AgentId,
    agent_name: &'a str,
    user_prompt: &'a str,
    agent_response: &'a str,
    agent_summary: &'a str,
) -> TemplateContext<'a> {
    let host = hostname();
    let (cwd, cwd_basename) = cwd_parts();
    TemplateContext {
        hook: hook.as_str(),
        reason: "",
        session: SessionTemplateContext { id: "" },
        agent: AgentTemplateContext {
            address: String::new(),
            id: agent_id.as_ref(),
            name: agent_name,
        },
        host,
        cwd,
        cwd_basename,
        turn: TurnTemplateContext {
            user_prompt,
            agent_response,
            agent_summary,
        },
    }
}

/// Closed identity of a notification trigger and its external hook name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NotificationHook {
    /// An authorized agent explicitly requested a decision or action.
    RequestAttention,
    /// User submitted a main-agent prompt.
    Start,
    /// Main-agent turn reached its final response.
    End,
    /// One agent remained idle past its configured deadline.
    Idle,
    /// Every loaded agent in a session remained idle past its configured
    /// deadline.
    IdleAll,
}

impl NotificationHook {
    /// Returns the stable configuration, template, and display spelling of this
    /// hook.
    fn as_str(self) -> &'static str {
        match self {
            Self::RequestAttention => "request_attention",
            Self::Start => "agent_start",
            Self::End => "agent_end",
            Self::Idle => "agent_idle",
            Self::IdleAll => "agent_idle_all",
        }
    }
}

/// Runtime template context available to all configured hook actions.
#[derive(serde::Serialize)]
struct TemplateContext<'a> {
    /// Name of the hook currently being rendered, e.g. `agent_start`.
    hook: &'a str,
    /// Short action requested by this agent, empty for other hooks.
    reason: &'a str,
    /// Session hosting an explicit attention request.
    session: SessionTemplateContext<'a>,
    /// Agent identity and display-name fields for the triggering agent.
    agent: AgentTemplateContext<'a>,
    /// Hostname of the machine running the extension process.
    host: String,
    /// Current working directory of the extension process.
    cwd: String,
    /// Basename of [`TemplateContext::cwd`] for compact notification titles.
    cwd_basename: String,
    /// Last visible user/assistant turn text for turn-aware templates.
    turn: TurnTemplateContext<'a>,
}

/// Agent fields exposed to notification hook templates.
#[derive(serde::Serialize)]
struct AgentTemplateContext<'a> {
    /// Routable address of the agent behind an attention request.
    address: String,
    /// Stable agent id, exposed as `agent.id`.
    id: &'a str,
    /// Durable display name, or the id fallback, exposed as `agent.name`.
    name: &'a str,
}

/// Session identity exposed to attention hooks.
#[derive(serde::Serialize)]
struct SessionTemplateContext<'a> {
    /// Stable ID supplied by the harness.
    id: &'a str,
}

impl<'a> TemplateContext<'a> {
    fn set_attention(&mut self, session_id: &'a str, reason: &'a str) {
        self.session.id = session_id;
        self.agent.address = format!("&{session_id}/@{}", self.agent.id);
        self.reason = reason;
    }
}

/// Last known turn text exposed to notification hook templates.
#[derive(serde::Serialize)]
struct TurnTemplateContext<'a> {
    /// Last user prompt text, exposed as `turn.user_prompt`.
    user_prompt: &'a str,
    /// Last final assistant response text, exposed as `turn.agent_response`.
    agent_response: &'a str,
    /// Optional idle-summary response text, exposed as `turn.agent_summary`.
    agent_summary: &'a str,
}

/// Phase of a single configured idle hook in the idle-watch state machine.
enum IdleState {
    WaitingIdle { deadline: Instant },
    WaitingSummary { query_id: String, deadline: Instant },
}

impl IdleState {
    fn deadline(&self) -> Instant {
        match self {
            Self::WaitingIdle { deadline } | Self::WaitingSummary { deadline, .. } => *deadline,
        }
    }
}

/// Configured idle-hook selector and optional session ownership for one timer.
enum PendingIdleTarget {
    /// An `agent_idle` hook at its raw configured index.
    Agent {
        /// Index into `ExtConfig::agent_idle`.
        hook_index: usize,
    },
    /// An `agent_idle_all` hook at its raw configured index and owning session.
    Session {
        /// Session whose all-idle transition armed this timer.
        session_id: tau_proto::SessionId,
        /// Index into `ExtConfig::agent_idle_all`.
        hook_index: usize,
    },
}

impl PendingIdleTarget {
    /// Returns the stable notification-hook identity for this target.
    fn hook(&self) -> NotificationHook {
        match self {
            Self::Agent { .. } => NotificationHook::Idle,
            Self::Session { .. } => NotificationHook::IdleAll,
        }
    }

    /// Selects this target's configured idle hook.
    fn configured_hook<'a>(&self, config: &'a ExtConfig) -> &'a IdleHookConfig {
        match self {
            Self::Agent { hook_index } => &config.agent_idle[*hook_index],
            Self::Session { hook_index, .. } => &config.agent_idle_all[*hook_index],
        }
    }

    /// Returns this all-idle target's owning session, if it has one.
    fn session_id(&self) -> Option<&tau_proto::SessionId> {
        match self {
            Self::Agent { .. } => None,
            Self::Session { session_id, .. } => Some(session_id),
        }
    }
}

/// Pending runtime state for one configured idle hook.
struct PendingIdleHook {
    /// Configured hook selector and optional all-idle session ownership.
    target: PendingIdleTarget,
    /// Agent whose completed work supplies template context.
    agent_id: tau_proto::AgentId,
    /// Last user prompt text rendered into idle templates.
    user_prompt: String,
    /// Last assistant response text rendered into idle templates.
    agent_response: String,
    /// Current state-machine phase for this timer.
    state: IdleState,
}

/// Last turn text used when rendering an all-idle hook.
#[derive(Clone, Default)]
struct AllIdleTurnContext {
    /// Last user prompt seen for this agent.
    user_prompt: String,
    /// Last final assistant response seen for this agent.
    agent_response: String,
}

/// Per-session state used to detect all-agents-idle transitions.
#[derive(Default)]
struct SessionIdleTracker {
    /// Loaded agents by session id.
    session_agents: HashMap<tau_proto::SessionId, HashSet<tau_proto::AgentId>>,
    /// Reverse index from loaded agent id to containing sessions.
    agent_sessions: HashMap<tau_proto::AgentId, HashSet<tau_proto::SessionId>>,
    /// Agents currently reported running by harness-owned agent state.
    busy_agents: HashSet<tau_proto::AgentId>,
}

impl SessionIdleTracker {
    fn load_agent(&mut self, session_id: tau_proto::SessionId, agent_id: tau_proto::AgentId) {
        self.session_agents
            .entry(session_id.clone())
            .or_default()
            .insert(agent_id.clone());
        self.agent_sessions
            .entry(agent_id)
            .or_default()
            .insert(session_id);
    }

    fn unload_agent(
        &mut self,
        session_id: &tau_proto::SessionId,
        agent_id: &tau_proto::AgentId,
    ) -> Option<tau_proto::SessionId> {
        let was_busy = self.busy_agents.remove(agent_id);
        let mut session_is_idle = false;
        if let Some(agents) = self.session_agents.get_mut(session_id) {
            agents.remove(agent_id);
            session_is_idle = !agents.is_empty() && agents.is_disjoint(&self.busy_agents);
            if agents.is_empty() {
                self.session_agents.remove(session_id);
            }
        }
        if let Some(sessions) = self.agent_sessions.get_mut(agent_id) {
            sessions.remove(session_id);
            if sessions.is_empty() {
                self.agent_sessions.remove(agent_id);
            }
        }
        (was_busy && session_is_idle).then(|| session_id.clone())
    }

    fn shutdown_session(&mut self, session_id: &tau_proto::SessionId) -> Vec<tau_proto::AgentId> {
        let Some(agents) = self.session_agents.remove(session_id) else {
            return Vec::new();
        };
        let mut removed_agents = Vec::new();
        for agent_id in agents {
            if let Some(sessions) = self.agent_sessions.get_mut(&agent_id) {
                sessions.remove(session_id);
                if sessions.is_empty() {
                    self.agent_sessions.remove(&agent_id);
                    self.busy_agents.remove(&agent_id);
                    removed_agents.push(agent_id);
                }
            }
        }
        removed_agents
    }

    fn mark_busy(&mut self, agent_id: tau_proto::AgentId) {
        self.busy_agents.insert(agent_id);
    }

    fn mark_idle(&mut self, agent_id: &tau_proto::AgentId) -> Vec<tau_proto::SessionId> {
        let was_busy = self.busy_agents.remove(agent_id);
        if was_busy {
            self.idle_sessions_for_agent(agent_id)
        } else {
            Vec::new()
        }
    }

    fn sessions_for_agent(&self, agent_id: &tau_proto::AgentId) -> Vec<tau_proto::SessionId> {
        self.agent_sessions
            .get(agent_id)
            .map(|sessions| sessions.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn idle_sessions_for_agent(&self, agent_id: &tau_proto::AgentId) -> Vec<tau_proto::SessionId> {
        self.sessions_for_agent(agent_id)
            .into_iter()
            .filter(|session_id| {
                self.session_agents.get(session_id).is_some_and(|agents| {
                    !agents.is_empty() && agents.is_disjoint(&self.busy_agents)
                })
            })
            .collect()
    }
}
fn display_name_for_agent(
    display_names: &HashMap<tau_proto::AgentId, String>,
    agent_id: &tau_proto::AgentId,
) -> String {
    display_names
        .get(agent_id)
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| agent_id.to_string())
}

fn response_text(items: &[tau_proto::ContextItem]) -> String {
    let mut out = String::new();
    for item in items {
        let tau_proto::ContextItem::Message(message) = item else {
            continue;
        };
        if message.role != tau_proto::ContextRole::Assistant
            || message.phase == Some(tau_proto::MessagePhase::PartialAnswer)
        {
            continue;
        }
        for part in &message.content {
            let (tau_proto::ContentPart::Text { text }
            | tau_proto::ContentPart::SyntheticCompactionSummary { text }
            | tau_proto::ContentPart::HarnessInternalText { text, .. }) = part
            else {
                continue;
            };
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

fn tool_call_ids(
    items: &[tau_proto::ContextItem],
) -> impl Iterator<Item = tau_proto::ToolCallId> + '_ {
    items.iter().filter_map(|item| {
        let tau_proto::ContextItem::ToolCall(tool_call) = item else {
            return None;
        };
        Some(tool_call.call_id.clone())
    })
}

impl PendingIdleHook {
    fn deadline(&self) -> Instant {
        self.state.deadline()
    }
}

/// User-supplied configuration for this extension. See the crate's
/// `README.md` for the full schema and worked examples.
#[derive(serde::Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields, rename_all = "snake_case")]
struct ExtConfig {
    /// Actions to run when a user-authored prompt starts a main-agent turn.
    agent_start: Vec<HookConfig>,
    /// Actions to run on an explicit attention request from any agent.
    request_attention: Vec<HookConfig>,
    /// Actions to run when the main-agent turn reaches its final response.
    agent_end: Vec<HookConfig>,
    /// Actions to run after one agent remains idle past a configured delay.
    agent_idle: Vec<IdleHookConfig>,
    /// Actions to run after every loaded agent in a session is idle.
    agent_idle_all: Vec<IdleHookConfig>,
}

impl ExtConfig {
    fn validate(&self) -> Result<(), String> {
        validate_hooks(NotificationHook::Start, &self.agent_start)?;
        validate_hooks(NotificationHook::RequestAttention, &self.request_attention)?;
        validate_hooks(NotificationHook::End, &self.agent_end)?;
        for idle in &self.agent_idle {
            validate_hook(NotificationHook::Idle, &idle.hook)?;
        }
        for idle in &self.agent_idle_all {
            validate_hook(NotificationHook::IdleAll, &idle.hook)?;
        }
        Ok(())
    }
}

/// One notification action run by a hook.
#[derive(serde::Deserialize, Debug, Default, Clone)]
#[serde(default, deny_unknown_fields)]
struct HookConfig {
    /// Emit a terminal bell when this action runs.
    bell: bool,
    /// Optional command argv. Every argv element is rendered as a Handlebars
    /// template.
    command: Option<Vec<String>>,
    /// Optional OSC 1337 SetUserVar action. Both key and value are templates.
    osc1337: Option<Osc1337Config>,
}

/// OSC 1337 SetUserVar action templates.
#[derive(serde::Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Osc1337Config {
    /// User-var key template.
    key: String,
    /// User-var value template.
    value: String,
}

/// One `agent_idle` hook with idle-specific settings.
#[derive(serde::Deserialize, Debug, Clone, Default)]
#[serde(default, deny_unknown_fields)]
struct IdleHookConfig {
    /// Base action fields for this idle hook.
    #[serde(flatten)]
    hook: HookConfig,
    /// Idle delay, in seconds, before this hook fires.
    delay_seconds: Option<u64>,
    /// Whether this idle hook first asks the agent for a one-sentence summary.
    agent_summary: bool,
}
impl IdleHookConfig {
    fn delay_duration(&self, default_delay: Duration) -> Duration {
        self.delay_seconds
            .map(Duration::from_secs)
            .unwrap_or(default_delay)
    }
}
/// Run the extension against process standard input and output.
///
/// This is the production entry point used by the crate binary. It initializes
/// logging with the extension's tracing target before entering the protocol
/// loop.
///
/// # Errors
///
/// Returns protocol I/O, handshake, event encoding, or hook template-rendering
/// failures that prevent the extension from continuing. Configuration parse and
/// validation failures are reported to the harness as `ConfigError` frames and
/// are not returned from this function.
pub fn run_stdio() -> Result<(), Box<dyn Error>> {
    tau_client::init_logging_for(LOG_TARGET);
    tracing::info!(
        target: LOG_TARGET,
        package = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
        revision = tau_client::package_build_identity!().revision.as_deref().unwrap_or("unknown"),
        "extension startup identity"
    );
    run(std::io::stdin(), std::io::stdout())
}

/// Run the extension protocol over arbitrary reader and writer streams.
///
/// This uses [`DEFAULT_IDLE_SECONDS`] as the default idle delay for configured
/// idle hooks that omit `delay_seconds`.
///
/// # Errors
///
/// Returns protocol I/O, handshake, event encoding, or hook template-rendering
/// failures that prevent the extension from continuing. Configuration parse and
/// validation failures are reported to the harness as `ConfigError` frames and
/// are not returned from this function.
pub fn run<R, W>(reader: R, writer: W) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    run_with_idle(reader, writer, Duration::from_secs(DEFAULT_IDLE_SECONDS))
}

/// Test-friendly entry point. Lets unit tests drop the idle window
/// to a few hundred milliseconds so the timeout path is observable
/// without slowing the suite. Uses [`SUMMARY_TIMEOUT_SECONDS`] for
/// the summary fallback timer; tests that exercise the fallback path
/// directly should call [`run_with_idle_and_summary_timeout`] with a
/// shorter summary timeout instead.
///
/// # Errors
///
/// Returns protocol I/O, handshake, event encoding, or hook template-rendering
/// failures that prevent the extension from continuing. Configuration parse and
/// validation failures are reported to the harness as `ConfigError` frames and
/// are not returned from this function.
pub fn run_with_idle<R, W>(
    reader: R,
    writer: W,
    idle_duration: Duration,
) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    run_with_idle_and_summary_timeout(
        reader,
        writer,
        idle_duration,
        Duration::from_secs(SUMMARY_TIMEOUT_SECONDS),
    )
}

/// Test-friendly entry point with an overridable summary fallback
/// timeout. Useful for exercising the wedged-agent path without
/// blocking the test suite for [`SUMMARY_TIMEOUT_SECONDS`] seconds.
///
/// # Errors
///
/// Returns protocol I/O, handshake, event encoding, or hook template-rendering
/// failures that prevent the extension from continuing. Configuration parse and
/// validation failures are reported to the harness as `ConfigError` frames and
/// are not returned from this function.
pub fn run_with_idle_and_summary_timeout<R, W>(
    reader: R,
    writer: W,
    idle_duration: Duration,
    summary_timeout: Duration,
) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let runtime = TauExtensionRunner::new(StdNotificationsExtension).start_manual_loop(
        reader,
        writer,
        NotificationLoop::new(idle_duration),
    )?;
    NotificationLoop::run(runtime, summary_timeout)
}

/// Tau-client declaration for the std-notifications protocol peer.
struct StdNotificationsExtension;

impl TauExtension for StdNotificationsExtension {
    type State = NotificationLoop;

    fn name(&self) -> &'static str {
        "tau-ext-std-notifications"
    }

    fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
        builder.build_identity(tau_client::package_build_identity!());
        builder
            .ready_message("std-notifications ready")
            .configure_raw(handle_configure);
        // Subscribe-time catch-up delivers prior prompts/results as
        // replay-marked frames; every delivery handler is live-only so
        // sounds and idle nudges only fire for live activity.
        for event_name in subscribed_events() {
            builder.on_raw_live(EventSelector::Exact(event_name), handle_live_delivery);
        }
    }
}

fn subscribed_events() -> [tau_proto::EventName; 23] {
    [
        tau_proto::EventName::PROVIDER_PROMPT_SUBMITTED,
        tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
        tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
        tau_proto::EventName::AGENT_PROMPT_STARTED,
        tau_proto::EventName::AGENT_PROMPT_TERMINATED,
        tau_proto::EventName::AGENT_STARTED,
        tau_proto::EventName::AGENT_DISPLAY_NAME_SET,
        tau_proto::EventName::AGENT_ATTENTION_REQUESTED,
        tau_proto::EventName::AGENT_STATE,
        tau_proto::EventName::SESSION_STARTED,
        tau_proto::EventName::SESSION_AGENT_LOADED,
        tau_proto::EventName::SESSION_AGENT_UNLOADED,
        tau_proto::EventName::SESSION_SHUTDOWN,
        tau_proto::EventName::AGENT_START_ACCEPTED,
        // Immediate-then-periodic coalesced typing pings from the UI bump the
        // idle deadline so the desktop notification doesn't fire mid-sentence.
        tau_proto::EventName::UI_PROMPT_DRAFT,
        tau_proto::EventName::TOOL_REQUEST,
        tau_proto::EventName::TOOL_RESULT,
        tau_proto::EventName::TOOL_ERROR,
        tau_proto::EventName::PROVIDER_TOOL_RESULT,
        tau_proto::EventName::PROVIDER_TOOL_ERROR,
        tau_proto::EventName::TOOL_BACKGROUND_RESULT,
        tau_proto::EventName::TOOL_BACKGROUND_ERROR,
        // Side-query results come back point-to-point from the harness, but
        // subscribe defensively in case the broadcast form ever appears.
        tau_proto::EventName::AGENT_START_RESULT,
    ]
}

fn handle_configure(cx: RawConfigureContext<'_, NotificationLoop>) -> tau_client::ClientResult<()> {
    let cfg: ExtConfig = cx.parse_config()?;
    cx.state.apply_config(cfg)
}

fn handle_live_delivery(cx: RawEventContext<'_, NotificationLoop>) -> tau_client::ClientResult<()> {
    let event = cx.event().clone();
    cx.state.handle_live_event(event, &cx.handle())
}

/// Mutable state for the std-notifications protocol loop.
///
/// The loop keeps per-agent visible-turn state (`agent_turns`, prompt ids, and
/// background-tool owners) separate from per-agent idle timers (`idle`) and
/// all-agents-idle state (`idle_all`, `session_idle`, `all_idle_context`).
/// All-idle tracking is updated before sub-agent filtering because
/// harness-owned `agent.state` and session membership are the source of truth,
/// while user-visible prompt/end hooks must ignore extension side
/// conversations.
struct NotificationLoop {
    /// Immutable Tau session identity observed from the first lifecycle fact.
    bound_session_id: Option<tau_proto::SessionId>,
    /// Default idle window used for hooks without an explicit delay.
    idle_duration: Duration,
    /// Last valid live extension configuration accepted from the harness.
    /// Reloading this clears pending idle hooks so stale hook indices cannot
    /// render against a new configuration.
    config: ExtConfig,
    /// Pending per-agent idle hooks armed after a completed user turn.
    idle: Vec<PendingIdleHook>,
    /// Pending all-agents-idle hooks keyed by tracked session membership.
    idle_all: Vec<PendingIdleHook>,
    /// Session membership and busy/idle state used to detect all-idle
    /// transitions.
    session_idle: SessionIdleTracker,
    /// Last visible turn text by agent for future all-idle template rendering.
    all_idle_context: HashMap<tau_proto::AgentId, AllIdleTurnContext>,
    /// Summary side agents by pending idle-summary query id. Entries are added
    /// on matching `agent.start_accepted` and removed when the matching
    /// `agent.start_result` arrives, so this extension's own side agents do not
    /// perturb all-idle membership or busy tracking while producing a summary.
    ignored_summary_agents: HashMap<String, tau_proto::AgentId>,
    /// Durable agent display names used by hook template contexts.
    agent_display_names: HashMap<tau_proto::AgentId, String>,
    /// Per-agent visible-turn state. This is intentionally not global: Tau can
    /// have multiple loaded agents with interleaved user-originated turns.
    agent_turns: HashMap<tau_proto::AgentId, AgentTurnState>,
    /// Owner index for tool calls whose owning agent is known.
    tool_call_agents: HashMap<tau_proto::ToolCallId, tau_proto::AgentId>,
    /// Owner index for agent prompt ids whose owning agent is known.
    agent_prompt_agents: HashMap<tau_proto::AgentPromptId, tau_proto::AgentId>,
    /// Whether inbound input is closed while idle notifications may still be
    /// pending.
    input_closed: bool,
    /// Provider response prompt ids already consumed for end-of-turn
    /// notification logic.
    completed_response_prompts: HashSet<tau_proto::AgentPromptId>,
    /// Process-generation nonce and sequence for idle-summary query ids.
    summary_query_ids: SummaryQueryIds,
}

/// Generates query ids that remain distinct across extension respawns.
struct SummaryQueryIds {
    /// Random process-generation nonce.
    run_nonce: u128,
    /// Monotonic request sequence within this process generation.
    next: u64,
}

impl SummaryQueryIds {
    /// Start one independently namespaced process-generation sequence.
    fn new() -> Self {
        Self {
            run_nonce: rand::random(),
            next: 0,
        }
    }

    /// Mint the next idle-summary correlation id.
    fn next_id(&mut self) -> String {
        let query_id = format!("idle-{:032x}-{}", self.run_nonce, self.next);
        self.next = self.next.saturating_add(1);
        query_id
    }
}

/// Input selected by the notification policy loop.
enum LoopInput {
    /// A harness message should be dispatched through tau-client handlers.
    Message(HarnessOutputMessage),
    /// The harness input stream reached clean EOF.
    InputClosed,
    /// The next idle or summary deadline elapsed.
    Timeout,
}

impl NotificationLoop {
    fn new(idle_duration: Duration) -> Self {
        Self {
            idle_duration,
            bound_session_id: None,
            config: ExtConfig::default(),
            idle: Vec::new(),
            idle_all: Vec::new(),
            session_idle: SessionIdleTracker::default(),
            all_idle_context: HashMap::new(),
            ignored_summary_agents: HashMap::new(),
            agent_display_names: HashMap::new(),
            agent_turns: HashMap::new(),
            tool_call_agents: HashMap::new(),
            agent_prompt_agents: HashMap::new(),
            input_closed: false,
            completed_response_prompts: HashSet::new(),
            summary_query_ids: SummaryQueryIds::new(),
        }
    }

    fn run(
        mut runtime: ManualExtensionRuntime<Self>,
        summary_timeout: Duration,
    ) -> Result<(), Box<dyn Error>> {
        loop {
            let input = match recv_next_idle_or_message(&mut runtime) {
                Ok(input) => input,
                Err(error) => {
                    let _ = runtime.finish();
                    return Err(Box::new(error));
                }
            };
            match input {
                LoopInput::Message(message) => match runtime.dispatch_one(message) {
                    Ok(DispatchOutcome::Continue) => {}
                    Ok(DispatchOutcome::Disconnect(_)) => {
                        let _state = runtime.finish_detached();
                        return Ok(());
                    }
                    Ok(DispatchOutcome::StopRequested) => break,
                    Err(error) => {
                        let _ = runtime.finish();
                        return Err(Box::new(error));
                    }
                },
                LoopInput::InputClosed => {
                    runtime.state_mut().input_closed = true;
                    if runtime.state().no_pending_idle_hooks() {
                        break;
                    }
                }
                LoopInput::Timeout => {
                    let handle = runtime.handle();
                    if let Err(error) = runtime
                        .state_mut()
                        .process_timeout(&handle, summary_timeout)
                    {
                        let _ = runtime.finish();
                        return Err(error);
                    }
                    if runtime.state().input_closed && runtime.state().no_pending_idle_hooks() {
                        break;
                    }
                }
            }
        }
        runtime.finish()?;
        Ok(())
    }

    fn no_pending_idle_hooks(&self) -> bool {
        self.idle.is_empty() && self.idle_all.is_empty()
    }

    fn next_deadline(&self) -> Option<Instant> {
        next_idle_deadline(&self.idle)
            .into_iter()
            .chain(next_idle_deadline(&self.idle_all))
            .min()
    }

    fn apply_config(&mut self, cfg: ExtConfig) -> tau_client::ClientResult<()> {
        if let Err(message) = cfg.validate() {
            tracing::warn!(target: LOG_TARGET, error = %message, "rejecting config");
            return Err(ClientError::handler(message));
        }
        self.idle.clear();
        self.idle_all.clear();
        tracing::info!(
            target: LOG_TARGET,
            agent_start = cfg.agent_start.len(),
            agent_end = cfg.agent_end.len(),
            agent_idle = cfg.agent_idle.len(),
            agent_idle_all = cfg.agent_idle_all.len(),
            "applied config",
        );
        self.config = cfg;
        Ok(())
    }

    fn handle_live_event(
        &mut self,
        event: Event,
        handle: &ClientHandle,
    ) -> tau_client::ClientResult<()> {
        match &event {
            Event::AgentAttentionRequested(request) => {
                if self.config.request_attention.is_empty() {
                    return Ok(());
                }
                let name = display_name_for_agent(&self.agent_display_names, &request.agent_id);
                let mut ctx = template_context(
                    NotificationHook::RequestAttention,
                    &request.agent_id,
                    &name,
                    "",
                    "",
                    "",
                );
                ctx.set_attention(request.session_id.as_str(), &request.reason);
                return emit_hooks(handle, &self.config.request_attention, &ctx)
                    .map_err(|error| ClientError::handler(error.to_string()));
            }
            Event::SessionStarted(started) => match self.bound_session_id.as_ref() {
                Some(bound) if bound != &started.session_id => {
                    return Err(ClientError::handler(format!(
                        "immutable session mismatch: expected `{bound}`, received `{}`",
                        started.session_id
                    )));
                }
                Some(_) => return Ok(()),
                None => self.bound_session_id = Some(started.session_id.clone()),
            },
            Event::SessionAgentLoaded(loaded)
                if self.bound_session_id.as_ref() != Some(&loaded.session_id) =>
            {
                return Err(ClientError::handler(
                    "loaded-agent event does not match immutable session",
                ));
            }
            Event::SessionAgentUnloaded(unloaded)
                if self.bound_session_id.as_ref() != Some(&unloaded.session_id) =>
            {
                return Err(ClientError::handler(
                    "unloaded-agent event does not match immutable session",
                ));
            }
            Event::SessionShutdown(shutdown)
                if self.bound_session_id.as_ref() != Some(&shutdown.session_id) =>
            {
                return Err(ClientError::handler(
                    "shutdown event does not match immutable session",
                ));
            }
            _ => {}
        }
        tracing::trace!(target: LOG_TARGET, name = %event.name(), "event received");
        self.update_all_idle_tracking(&event, self.idle_duration);
        if is_sub_agent_event(&event) {
            tracing::trace!(target: LOG_TARGET, name = %event.name(), "skipping sub-agent event");
            return Ok(());
        }
        self.handle_user_event(event, handle)
            .map_err(|error| ClientError::handler(error.to_string()))
    }

    fn update_all_idle_tracking(&mut self, event: &Event, idle_duration: Duration) {
        match event {
            Event::SessionAgentLoaded(loaded) => self.track_loaded_agent(loaded),
            Event::SessionAgentUnloaded(unloaded) => {
                self.track_unloaded_agent(unloaded, idle_duration);
            }
            Event::SessionShutdown(shutdown) => {
                self.track_session_shutdown(&shutdown.session_id);
            }
            Event::AgentState(state) => self.track_agent_state(state, idle_duration),
            Event::StartAgentAccepted(accepted)
                if pending_idle_summary_query(&self.idle, &self.idle_all, &accepted.query_id) =>
            {
                self.ignored_summary_agents
                    .insert(accepted.query_id.clone(), accepted.agent_id.clone());
            }
            Event::ProviderResponseFinished(finished)
                if finished.originator.is_user()
                    && !finished.stop_reason.requests_tool_calls()
                    && finished.stop_reason != tau_proto::ProviderStopReason::Continue =>
            {
                let user_prompt = self
                    .agent_turns
                    .get(&finished.agent_id)
                    .map(|turn| turn.last_user_prompt().to_owned())
                    .unwrap_or_default();
                self.all_idle_context.insert(
                    finished.agent_id.clone(),
                    AllIdleTurnContext {
                        user_prompt,
                        agent_response: response_text(&finished.output_items),
                    },
                );
            }
            _ => {}
        }
    }

    fn track_session_shutdown(&mut self, session_id: &tau_proto::SessionId) {
        let removed_agents = self.session_idle.shutdown_session(session_id);
        let removed_summary_queries: HashSet<_> = self
            .idle_all
            .iter()
            .filter(|pending| pending.target.session_id() == Some(session_id))
            .filter_map(pending_idle_summary_query_id)
            .map(str::to_owned)
            .collect();
        self.idle_all
            .retain(|pending| pending.target.session_id() != Some(session_id));
        for agent_id in removed_agents {
            self.all_idle_context.remove(&agent_id);
        }
        for query_id in removed_summary_queries {
            self.ignored_summary_agents.remove(&query_id);
        }
    }

    fn track_loaded_agent(&mut self, loaded: &tau_proto::SessionAgentLoaded) {
        if !self
            .ignored_summary_agents
            .values()
            .any(|agent_id| agent_id == &loaded.agent_id)
        {
            self.session_idle
                .load_agent(loaded.session_id.clone(), loaded.agent_id.clone());
        }
    }

    fn track_unloaded_agent(
        &mut self,
        unloaded: &tau_proto::SessionAgentUnloaded,
        idle_duration: Duration,
    ) {
        if let Some(session_id) = self
            .session_idle
            .unload_agent(&unloaded.session_id, &unloaded.agent_id)
        {
            let context = self
                .all_idle_context
                .get(&unloaded.agent_id)
                .cloned()
                .unwrap_or_default();
            arm_idle_all_hooks(
                &mut self.idle_all,
                session_id,
                idle_duration,
                &self.config,
                unloaded.agent_id.clone(),
                context.user_prompt,
                context.agent_response,
            );
        }
    }

    fn track_agent_state(&mut self, state: &tau_proto::AgentStateChanged, idle_duration: Duration) {
        match state.state {
            tau_proto::AgentRuntimeState::Running => self.track_running_agent(&state.agent_id),
            tau_proto::AgentRuntimeState::Idle => {
                self.track_idle_agent(&state.agent_id, idle_duration)
            }
        }
    }

    fn track_running_agent(&mut self, agent_id: &tau_proto::AgentId) {
        if self
            .ignored_summary_agents
            .values()
            .any(|summary_agent_id| summary_agent_id == agent_id)
        {
            return;
        }
        self.session_idle.mark_busy(agent_id.clone());
        let running_sessions = self.session_idle.sessions_for_agent(agent_id);
        self.idle_all.retain(|pending| {
            pending
                .target
                .session_id()
                .is_none_or(|session_id| !running_sessions.contains(session_id))
        });
    }

    fn track_idle_agent(&mut self, agent_id: &tau_proto::AgentId, idle_duration: Duration) {
        for session_id in self.session_idle.mark_idle(agent_id) {
            let context = self
                .all_idle_context
                .get(agent_id)
                .cloned()
                .unwrap_or_default();
            arm_idle_all_hooks(
                &mut self.idle_all,
                session_id,
                idle_duration,
                &self.config,
                agent_id.clone(),
                context.user_prompt,
                context.agent_response,
            );
        }
    }

    fn handle_user_event(
        &mut self,
        event: Event,
        handle: &ClientHandle,
    ) -> Result<(), Box<dyn Error>> {
        match event {
            Event::AgentStarted(started) => {
                self.set_display_name(started.agent_id, started.display_name.as_deref());
            }
            Event::AgentDisplayNameSet(name) => {
                self.set_display_name(name.agent_id, Some(&name.display_name));
            }
            Event::ProviderPromptSubmitted(prompt) => {
                self.handle_provider_prompt_submitted(prompt);
            }
            Event::AgentPromptSubmitted(prompt) => self.handle_agent_prompt(prompt, handle)?,
            Event::AgentPromptStarted(started) => self.handle_agent_prompt_started(started),
            Event::AgentPromptTerminated(terminated) => {
                self.handle_agent_prompt_terminated(terminated);
            }
            Event::UiPromptDraft(_) => self.extend_idle_deadlines(self.idle_duration),
            Event::ProviderResponseFinished(finished) => {
                self.handle_provider_response_finished(finished, handle)?;
            }
            Event::ToolRequest(request) => self.handle_tool_request(request),
            Event::ToolResult(result) | Event::ProviderToolResult(result) => {
                self.handle_tool_result(result);
            }
            Event::ToolError(error) | Event::ProviderToolError(error) => {
                self.handle_tool_error(error);
            }
            Event::ToolBackgroundResult(result) => {
                self.handle_background_tool_finished(result.call_id, result.originator, handle)?;
            }
            Event::ToolBackgroundError(error) => {
                self.handle_background_tool_finished(error.call_id, error.originator, handle)?;
            }
            Event::StartAgentResult(result) => self.handle_start_agent_result(result, handle)?,
            other => {
                tracing::trace!(target: LOG_TARGET, name = %other.name(), "ignoring unhandled event")
            }
        }
        Ok(())
    }

    fn set_display_name(&mut self, agent_id: tau_proto::AgentId, display_name: Option<&str>) {
        if let Some(display_name) = display_name.map(str::trim).filter(|name| !name.is_empty()) {
            self.agent_display_names
                .insert(agent_id, display_name.to_owned());
        }
    }

    fn handle_agent_prompt(
        &mut self,
        prompt: tau_proto::AgentPromptSubmitted,
        handle: &ClientHandle,
    ) -> Result<(), Box<dyn Error>> {
        self.set_display_name(prompt.agent_id.clone(), prompt.display_name.as_deref());
        self.idle
            .retain(|pending| pending.agent_id != prompt.agent_id);
        if prompt.message_class.is_internal() {
            tracing::trace!(target: LOG_TARGET, "skipping internal prompt submit");
            return Ok(());
        }
        let turn = self.agent_turns.entry(prompt.agent_id.clone()).or_default();
        if let Some(prompt_id) = turn.cancel_deferred_final_response() {
            self.completed_response_prompts.insert(prompt_id.clone());
            self.agent_prompt_agents.remove(&prompt_id);
        }
        if turn.begin_prompt(prompt.text) {
            let agent_name = display_name_for_agent(&self.agent_display_names, &prompt.agent_id);
            let ctx = template_context(
                NotificationHook::Start,
                &prompt.agent_id,
                &agent_name,
                turn.last_user_prompt(),
                "",
                "",
            );
            emit_hooks(handle, &self.config.agent_start, &ctx)?;
        }
        Ok(())
    }

    fn handle_provider_prompt_submitted(&mut self, prompt: tau_proto::ProviderPromptSubmitted) {
        if !prompt.originator.is_user() {
            return;
        }
        if let Some(agent_id) = self.agent_prompt_agents.get(&prompt.agent_prompt_id) {
            self.idle.retain(|pending| &pending.agent_id != agent_id);
        } else {
            tracing::trace!(
                target: LOG_TARGET,
                agent_prompt_id = %prompt.agent_prompt_id,
                "provider prompt has no known owning agent; leaving per-agent idle timers unchanged",
            );
        }
    }

    fn handle_agent_prompt_started(&mut self, started: tau_proto::AgentPromptStarted) {
        if !started.originator.is_user() {
            return;
        }
        self.agent_prompt_agents
            .insert(started.agent_prompt_id.clone(), started.agent_id.clone());
        self.agent_turns
            .entry(started.agent_id)
            .or_default()
            .record_prompt_started(started.agent_prompt_id);
    }

    fn handle_agent_prompt_terminated(&mut self, terminated: tau_proto::AgentPromptTerminated) {
        if !terminated.originator.is_user() {
            return;
        }
        self.completed_response_prompts
            .insert(terminated.agent_prompt_id.clone());
        self.agent_prompt_agents.remove(&terminated.agent_prompt_id);
        if let Some(turn) = self.agent_turns.get_mut(&terminated.agent_id) {
            if turn
                .current_prompt_id()
                .is_some_and(|prompt_id| prompt_id != &terminated.agent_prompt_id)
            {
                return;
            }
            if turn.deferred_final_matches(&terminated.agent_prompt_id) {
                let _ = turn.cancel_deferred_final_response();
            } else {
                turn.terminate_prompt_preserving_backgrounds();
            }
        }
    }

    fn extend_idle_deadlines(&mut self, idle_duration: Duration) {
        let now = Instant::now();
        for pending in self.idle.iter_mut().chain(self.idle_all.iter_mut()) {
            let delay = idle_hook_delay(&self.config, pending, idle_duration);
            if let IdleState::WaitingIdle { deadline } = &mut pending.state {
                *deadline = now + delay;
            }
        }
        if !self.no_pending_idle_hooks() {
            tracing::trace!(target: LOG_TARGET, "extended idle deadlines on prompt draft");
        }
    }

    fn handle_provider_response_finished(
        &mut self,
        finished: tau_proto::ProviderResponseFinished,
        handle: &ClientHandle,
    ) -> Result<(), Box<dyn Error>> {
        if finished.stop_reason.requests_tool_calls() {
            self.track_tool_call_owners(&finished);
            self.agent_prompt_agents.remove(&finished.agent_prompt_id);
        }
        if self.should_skip_finished_response(&finished) {
            return Ok(());
        }
        let active_background_tools_empty = self
            .agent_turns
            .get(&finished.agent_id)
            .is_none_or(AgentTurnState::background_tools_are_empty);
        if active_background_tools_empty {
            self.emit_finished_response(finished, handle)?;
        } else {
            self.defer_finished_response(finished);
        }
        Ok(())
    }

    fn should_skip_finished_response(
        &self,
        finished: &tau_proto::ProviderResponseFinished,
    ) -> bool {
        if finished.stop_reason.requests_tool_calls()
            || finished.stop_reason == tau_proto::ProviderStopReason::Continue
        {
            tracing::trace!(target: LOG_TARGET, stop_reason = ?finished.stop_reason, "skipping mid-turn ProviderResponseFinished");
            return true;
        }
        if self
            .completed_response_prompts
            .contains(&finished.agent_prompt_id)
        {
            tracing::trace!(target: LOG_TARGET, agent_prompt_id = %finished.agent_prompt_id, "skipping already-completed response");
            return true;
        }
        if self
            .agent_turns
            .get(&finished.agent_id)
            .is_some_and(AgentTurnState::is_completed)
        {
            tracing::trace!(target: LOG_TARGET, "skipping already-completed turn");
            return true;
        }
        false
    }

    fn track_tool_call_owners(&mut self, finished: &tau_proto::ProviderResponseFinished) {
        for call_id in tool_call_ids(&finished.output_items) {
            self.tool_call_agents
                .insert(call_id, finished.agent_id.clone());
        }
    }

    fn emit_finished_response(
        &mut self,
        finished: tau_proto::ProviderResponseFinished,
        handle: &ClientHandle,
    ) -> Result<(), Box<dyn Error>> {
        let agent_id = finished.agent_id.clone();
        self.agent_prompt_agents
            .insert(finished.agent_prompt_id.clone(), agent_id.clone());
        let agent_name = display_name_for_agent(&self.agent_display_names, &agent_id);
        let agent_response = response_text(&finished.output_items);
        let turn = self.agent_turns.entry(agent_id.clone()).or_default();
        turn.record_prompt_started(finished.agent_prompt_id.clone());
        emit_agent_end(
            handle,
            turn,
            &mut self.idle,
            self.idle_duration,
            &self.config,
            agent_id,
            agent_name,
            turn.last_user_prompt().to_owned(),
            agent_response,
        )?;
        self.completed_response_prompts
            .insert(finished.agent_prompt_id.clone());
        self.agent_prompt_agents.remove(&finished.agent_prompt_id);
        Ok(())
    }

    fn defer_finished_response(&mut self, finished: tau_proto::ProviderResponseFinished) {
        self.agent_prompt_agents
            .insert(finished.agent_prompt_id.clone(), finished.agent_id.clone());
        let turn = self.agent_turns.entry(finished.agent_id).or_default();
        turn.defer_final_response(
            finished.agent_prompt_id,
            response_text(&finished.output_items),
        );
        tracing::debug!(
            target: LOG_TARGET,
            active_background_tools = turn.background_tool_count(),
            "deferring end notification until background tools complete",
        );
    }

    fn handle_tool_error(&mut self, error: tau_proto::ToolError) {
        if error.originator.is_user() {
            self.tool_call_agents.remove(&error.call_id);
        }
    }

    fn handle_tool_request(&mut self, request: tau_proto::ToolRequest) {
        if request.originator.is_user() {
            self.tool_call_agents
                .insert(request.call_id, request.agent_id);
        }
    }

    fn handle_tool_result(&mut self, result: tau_proto::ToolResult) {
        if result.originator.is_user()
            && result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
        {
            let Some(agent_id) = self.tool_call_agents.get(&result.call_id).cloned() else {
                tracing::warn!(
                    target: LOG_TARGET,
                    "background tool placeholder has no known owning agent; ignoring for notifications",
                );
                return;
            };
            self.tool_call_agents
                .insert(result.call_id.clone(), agent_id.clone());
            let turn = self.agent_turns.entry(agent_id).or_default();
            turn.insert_background_tool(result.call_id);
            tracing::trace!(
                target: LOG_TARGET,
                active_background_tools = turn.background_tool_count(),
                "background tool started",
            );
        } else if result.originator.is_user() {
            self.tool_call_agents.remove(&result.call_id);
        }
    }

    fn handle_background_tool_finished(
        &mut self,
        call_id: tau_proto::ToolCallId,
        originator: tau_proto::PromptOriginator,
        handle: &ClientHandle,
    ) -> Result<(), Box<dyn Error>> {
        if !originator.is_user() {
            return Ok(());
        }
        let Some(agent_id) = self.tool_call_agents.remove(&call_id) else {
            return Ok(());
        };
        let Some(turn) = self.agent_turns.get_mut(&agent_id) else {
            return Ok(());
        };
        turn.remove_background_tool(&call_id);
        if let Some(prompt_id) = maybe_emit_deferred_agent_end(
            handle,
            turn,
            &mut self.idle,
            self.idle_duration,
            &self.config,
            &self.agent_display_names,
            &agent_id,
        )? {
            self.completed_response_prompts.insert(prompt_id.clone());
            self.agent_prompt_agents.remove(&prompt_id);
        }
        Ok(())
    }

    fn handle_start_agent_result(
        &mut self,
        result: tau_proto::StartAgentResult,
        handle: &ClientHandle,
    ) -> Result<(), Box<dyn Error>> {
        tracing::debug!(
            target: LOG_TARGET,
            query_id = %result.query_id,
            text_len = result.text.len(),
            error = ?result.error,
            idle_hooks = self.idle.len(),
            "received StartAgentResult",
        );
        self.ignored_summary_agents.remove(&result.query_id);
        let Some((is_all_idle, index)) = self.matching_summary_hook(&result.query_id) else {
            return Ok(());
        };
        let pending = if is_all_idle {
            self.idle_all.remove(index)
        } else {
            self.idle.remove(index)
        };
        let agent_summary = if result.error.is_some() {
            String::new()
        } else {
            truncate_for_summary_text(result.text.trim())
        };
        self.emit_summary_result(pending, &agent_summary, handle)
    }

    fn matching_summary_hook(&self, query_id: &str) -> Option<(bool, usize)> {
        self.idle
            .iter()
            .position(|pending| idle_summary_query_matches(pending, query_id))
            .map(|index| (false, index))
            .or_else(|| {
                self.idle_all
                    .iter()
                    .position(|pending| idle_summary_query_matches(pending, query_id))
                    .map(|index| (true, index))
            })
    }

    fn emit_summary_result(
        &mut self,
        pending: PendingIdleHook,
        agent_summary: &str,
        handle: &ClientHandle,
    ) -> Result<(), Box<dyn Error>> {
        let hook = configured_idle_hook(&self.config, &pending);
        let agent_name = display_name_for_agent(&self.agent_display_names, &pending.agent_id);
        emit_idle_hook(
            handle,
            IdleHookEmission {
                hook: pending.target.hook(),
                config: hook,
                agent_id: &pending.agent_id,
                agent_name: &agent_name,
                user_prompt: &pending.user_prompt,
                agent_response: &pending.agent_response,
                agent_summary,
            },
        )
    }

    fn process_timeout(
        &mut self,
        handle: &ClientHandle,
        summary_timeout: Duration,
    ) -> Result<(), Box<dyn Error>> {
        let now = Instant::now();
        process_due_idle_hooks(
            handle,
            &mut self.idle,
            now,
            &self.config,
            &self.agent_display_names,
            summary_timeout,
            &mut self.summary_query_ids,
            "idle",
        )?;
        process_due_idle_hooks(
            handle,
            &mut self.idle_all,
            now,
            &self.config,
            &self.agent_display_names,
            summary_timeout,
            &mut self.summary_query_ids,
            "all-idle",
        )?;
        Ok(())
    }
}

fn recv_next_idle_or_message(
    runtime: &mut ManualExtensionRuntime<NotificationLoop>,
) -> tau_client::ClientResult<LoopInput> {
    match (
        runtime.state().next_deadline(),
        runtime.state().input_closed,
    ) {
        (Some(deadline), false) => {
            match runtime.recv_timeout(deadline.saturating_duration_since(Instant::now()))? {
                ManualRuntimeInput::Message(message) => Ok(LoopInput::Message(message)),
                ManualRuntimeInput::Timeout => Ok(LoopInput::Timeout),
                ManualRuntimeInput::InputClosed => Ok(LoopInput::InputClosed),
            }
        }
        (None, false) => match runtime.recv()? {
            ManualRuntimeInput::Message(message) => Ok(LoopInput::Message(message)),
            ManualRuntimeInput::Timeout => unreachable!("recv without timeout cannot time out"),
            ManualRuntimeInput::InputClosed => Ok(LoopInput::InputClosed),
        },
        // Input closed but a notification is still pending: the output side is
        // independent, so honor the deadline instead of dropping it.
        (Some(deadline), true) => {
            let wait = deadline.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                thread::sleep(wait);
            }
            Ok(LoopInput::Timeout)
        }
        (None, true) => Ok(LoopInput::InputClosed),
    }
}

fn summary_instruction(user_prompt: &str, agent_response: &str) -> String {
    format!(
        "{SUMMARY_INSTRUCTION}\n\nRecent visible turn context follows. \
         Summarize only this captured context; do not mention these labels.\n\n\
         User prompt:\n{}\n\nAssistant response:\n{}",
        truncate_for_summary_context(user_prompt),
        truncate_for_summary_context(agent_response),
    )
}

fn truncate_for_summary_context(text: &str) -> String {
    truncate_utf8_with_marker(text, SUMMARY_CONTEXT_LIMIT_BYTES)
}

fn truncate_for_summary_text(text: &str) -> String {
    truncate_utf8_with_marker(text, SUMMARY_TEXT_LIMIT_BYTES)
}

fn truncate_utf8_with_marker(text: &str, limit_bytes: usize) -> String {
    if text.len() <= limit_bytes {
        text.to_owned()
    } else {
        let end = text
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index <= limit_bytes)
            .last()
            .unwrap_or(0);
        format!("{}… [truncated]", &text[..end])
    }
}

#[allow(clippy::too_many_arguments)]
fn process_due_idle_hooks(
    handle: &ClientHandle,
    pending_hooks: &mut Vec<PendingIdleHook>,
    now: Instant,
    config: &ExtConfig,
    agent_display_names: &HashMap<tau_proto::AgentId, String>,
    summary_timeout: Duration,
    summary_query_ids: &mut SummaryQueryIds,
    log_prefix: &str,
) -> Result<(), Box<dyn Error>> {
    while let Some(index) = pending_hooks
        .iter()
        .position(|pending| pending.deadline() <= now)
    {
        let mut pending = pending_hooks.remove(index);
        let hook = configured_idle_hook(config, &pending);
        match pending.state {
            IdleState::WaitingIdle { .. } if hook.agent_summary => {
                let query_id = summary_query_ids.next_id();
                log_idle_summary_request(&query_id, log_prefix);
                let instruction =
                    summary_instruction(&pending.user_prompt, &pending.agent_response);
                handle.emit_transient(Event::StartAgentRequest(StartAgentRequest {
                    trusted_internal_spans: Vec::new(),
                    parent_agent: None,
                    query_id: query_id.clone(),
                    instruction,
                    role: None,
                    input_stats: tau_proto::ToolUseStats::default(),
                    tool_call_id: None,
                    task_name: None,
                }))?;
                pending.state = IdleState::WaitingSummary {
                    query_id,
                    deadline: Instant::now() + summary_timeout,
                };
                pending_hooks.push(pending);
            }
            IdleState::WaitingIdle { .. } => {
                log_static_idle_notification(log_prefix);
                emit_due_idle_hook(handle, config, agent_display_names, &pending, "")?;
            }
            IdleState::WaitingSummary { .. } => {
                log_summary_timeout();
                emit_due_idle_hook(handle, config, agent_display_names, &pending, "")?;
            }
        }
    }
    Ok(())
}

/// Keep per-idle summary requests on the private debug surface.
fn log_idle_summary_request(query_id: &str, log_prefix: &str) {
    tracing::debug!(
        target: LOG_TARGET,
        query_id = %query_id,
        "{log_prefix} deadline elapsed, requesting agent summary",
    );
}

/// Keep per-idle static notifications on the private debug surface.
fn log_static_idle_notification(log_prefix: &str) {
    tracing::debug!(
        target: LOG_TARGET,
        "{log_prefix} deadline elapsed, emitting static notification",
    );
}

/// Keep per-idle summary timeouts on the private debug surface.
fn log_summary_timeout() {
    tracing::debug!(
        target: LOG_TARGET,
        "summary timed out, falling back to static notification",
    );
}

fn emit_due_idle_hook(
    handle: &ClientHandle,
    config: &ExtConfig,
    agent_display_names: &HashMap<tau_proto::AgentId, String>,
    pending: &PendingIdleHook,
    agent_summary: &str,
) -> Result<(), Box<dyn Error>> {
    let hook = configured_idle_hook(config, pending);
    let agent_name = display_name_for_agent(agent_display_names, &pending.agent_id);
    emit_idle_hook(
        handle,
        IdleHookEmission {
            hook: pending.target.hook(),
            config: hook,
            agent_id: &pending.agent_id,
            agent_name: &agent_name,
            user_prompt: &pending.user_prompt,
            agent_response: &pending.agent_response,
            agent_summary,
        },
    )
}
#[allow(clippy::too_many_arguments)]
fn emit_agent_end(
    handle: &ClientHandle,
    turn: &mut AgentTurnState,
    idle: &mut Vec<PendingIdleHook>,
    default_idle_duration: Duration,
    config: &ExtConfig,
    agent_id: tau_proto::AgentId,
    agent_name: String,
    user_prompt: String,
    agent_response: String,
) -> Result<(), Box<dyn Error>> {
    let ctx = template_context(
        NotificationHook::End,
        &agent_id,
        &agent_name,
        &user_prompt,
        &agent_response,
        "",
    );
    emit_hooks(handle, &config.agent_end, &ctx)?;
    turn.mark_completed();
    arm_idle_hooks(
        idle,
        default_idle_duration,
        config,
        agent_id,
        user_prompt,
        agent_response,
    );
    Ok(())
}

fn maybe_emit_deferred_agent_end(
    handle: &ClientHandle,
    turn: &mut AgentTurnState,
    idle: &mut Vec<PendingIdleHook>,
    default_idle_duration: Duration,
    config: &ExtConfig,
    agent_display_names: &HashMap<tau_proto::AgentId, String>,
    agent_id: &tau_proto::AgentId,
) -> Result<Option<tau_proto::AgentPromptId>, Box<dyn Error>> {
    if let Some((prompt_id, agent_response)) = turn.ready_deferred_final() {
        let prompt_id = prompt_id.clone();
        let agent_response = agent_response.to_owned();
        let agent_name = display_name_for_agent(agent_display_names, agent_id);
        emit_agent_end(
            handle,
            turn,
            idle,
            default_idle_duration,
            config,
            agent_id.clone(),
            agent_name,
            turn.last_user_prompt().to_owned(),
            agent_response,
        )?;
        return Ok(Some(prompt_id));
    }
    Ok(None)
}

fn arm_idle_hooks(
    idle: &mut Vec<PendingIdleHook>,
    default_idle_duration: Duration,
    config: &ExtConfig,
    agent_id: tau_proto::AgentId,
    user_prompt: String,
    agent_response: String,
) {
    idle.retain(|pending| pending.agent_id != agent_id);
    let now = Instant::now();
    for (hook_index, hook) in config.agent_idle.iter().enumerate() {
        idle.push(PendingIdleHook {
            target: PendingIdleTarget::Agent { hook_index },
            agent_id: agent_id.clone(),
            user_prompt: user_prompt.clone(),
            agent_response: agent_response.clone(),
            state: IdleState::WaitingIdle {
                deadline: now + hook.delay_duration(default_idle_duration),
            },
        });
    }
    if !idle.is_empty() {
        tracing::debug!(target: LOG_TARGET, count = idle.len(), "idle deadlines armed");
    }
}

fn arm_idle_all_hooks(
    idle_all: &mut Vec<PendingIdleHook>,
    session_id: tau_proto::SessionId,
    default_idle_duration: Duration,
    config: &ExtConfig,
    agent_id: tau_proto::AgentId,
    user_prompt: String,
    agent_response: String,
) {
    idle_all.retain(|pending| pending.target.session_id() != Some(&session_id));
    let now = Instant::now();
    for (hook_index, hook) in config.agent_idle_all.iter().enumerate() {
        idle_all.push(PendingIdleHook {
            target: PendingIdleTarget::Session {
                session_id: session_id.clone(),
                hook_index,
            },
            agent_id: agent_id.clone(),
            user_prompt: user_prompt.clone(),
            agent_response: agent_response.clone(),
            state: IdleState::WaitingIdle {
                deadline: now + hook.delay_duration(default_idle_duration),
            },
        });
    }
    if !idle_all.is_empty() {
        tracing::debug!(target: LOG_TARGET, count = idle_all.len(), "all-idle deadlines armed");
    }
}

fn pending_idle_summary_query(
    idle: &[PendingIdleHook],
    idle_all: &[PendingIdleHook],
    expected_query_id: &str,
) -> bool {
    idle.iter()
        .chain(idle_all)
        .any(|pending| idle_summary_query_matches(pending, expected_query_id))
}
fn idle_summary_query_matches(pending: &PendingIdleHook, expected_query_id: &str) -> bool {
    matches!(
        &pending.state,
        IdleState::WaitingSummary { query_id, .. } if query_id == expected_query_id
    )
}

fn pending_idle_summary_query_id(pending: &PendingIdleHook) -> Option<&str> {
    match &pending.state {
        IdleState::WaitingSummary { query_id, .. } => Some(query_id),
        IdleState::WaitingIdle { .. } => None,
    }
}

fn configured_idle_hook<'a>(
    config: &'a ExtConfig,
    pending: &PendingIdleHook,
) -> &'a IdleHookConfig {
    pending.target.configured_hook(config)
}

fn idle_hook_delay(
    config: &ExtConfig,
    pending: &PendingIdleHook,
    default_idle_duration: Duration,
) -> Duration {
    configured_idle_hook(config, pending).delay_duration(default_idle_duration)
}
fn next_idle_deadline(idle: &[PendingIdleHook]) -> Option<Instant> {
    idle.iter().map(PendingIdleHook::deadline).min()
}

fn emit_hooks(
    handle: &ClientHandle,
    hooks: &[HookConfig],
    ctx: &TemplateContext<'_>,
) -> Result<(), Box<dyn Error>> {
    for hook in hooks {
        emit_hook(handle, hook, ctx)?;
    }
    Ok(())
}

fn emit_hook(
    handle: &ClientHandle,
    hook: &HookConfig,
    ctx: &TemplateContext<'_>,
) -> Result<(), Box<dyn Error>> {
    if hook.bell {
        handle.emit(Event::TermBell(TermBell {}))?;
    }
    if let Some(osc) = &hook.osc1337 {
        let name = render_template(&osc.key, ctx)?;
        let value = render_template(&osc.value, ctx)?;
        match validate_osc1337_name(&name) {
            Ok(()) => {
                match validate_rendered_value_len("osc1337.value", &value, MAX_OSC1337_VALUE_LEN) {
                    Ok(()) => {
                        handle.emit(Event::Osc1337SetUserVar(Osc1337SetUserVar { name, value }))?
                    }
                    Err(_message) => {
                        tracing::warn!(
                            target: LOG_TARGET,
                            value_len = value.len(),
                            "skipping notification with oversized OSC 1337 user-var value",
                        );
                    }
                }
            }
            Err(_message) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    name_len = name.len(),
                    "skipping notification with invalid OSC 1337 user-var name",
                );
            }
        }
    }
    if let Some(command) = &hook.command {
        spawn_command(command, ctx);
    }
    Ok(())
}

fn validate_hooks(hook_name: NotificationHook, hooks: &[HookConfig]) -> Result<(), String> {
    for hook in hooks {
        validate_hook(hook_name, hook)?;
    }
    Ok(())
}

fn validate_hook(hook_name: NotificationHook, hook: &HookConfig) -> Result<(), String> {
    let name = hook_name.as_str();
    if !hook.bell && hook.command.is_none() && hook.osc1337.is_none() {
        return Err(format!(
            "{name} hook item must set bell, command, or osc1337"
        ));
    }
    let agent_id = tau_proto::AgentId::parse("agent").expect("valid test agent id");
    let mut ctx = template_context(
        hook_name,
        &agent_id,
        "Agent",
        "user prompt",
        "agent response",
        "agent summary",
    );
    if hook_name == NotificationHook::RequestAttention {
        ctx.set_attention("session", "attention reason");
    }
    if let Some(osc) = &hook.osc1337 {
        let rendered_key = render_template(&osc.key, &ctx)
            .map_err(|e| format!("{name} osc1337.key template failed: {e}"))?;
        validate_osc1337_name(&rendered_key)
            .map_err(|e| format!("{name} osc1337.key is invalid: {e}"))?;
        render_template(&osc.value, &ctx)
            .map_err(|e| format!("{name} osc1337.value template failed: {e}"))?;
    }
    if let Some(command) = &hook.command {
        if command.is_empty() {
            return Err(format!("{name} command must not be empty"));
        }
        for part in command {
            render_template(part, &ctx)
                .map_err(|e| format!("{name} command template failed: {e}"))?;
        }
    }
    Ok(())
}

fn render_template(template: &str, ctx: &TemplateContext<'_>) -> Result<String, Box<dyn Error>> {
    let mut handlebars = handlebars::Handlebars::new();
    handlebars.set_strict_mode(true);
    handlebars.register_escape_fn(handlebars::no_escape);
    handlebars.register_helper("json", Box::new(JsonHelper));
    handlebars.register_helper("concat", Box::new(ConcatHelper));
    Ok(handlebars.render_template(template, ctx)?)
}

/// Combine literal and data strings before escaping the whole JSON field.
struct ConcatHelper;

impl handlebars::HelperDef for ConcatHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        helper: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        let mut joined = String::new();
        for param in helper.params() {
            joined.push_str(param.value().as_str().ok_or_else(|| {
                handlebars::RenderErrorReason::Other("concat expects strings".into())
            })?);
        }
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
            joined,
        )))
    }
}

/// Handlebars helper that renders its first argument as a JSON literal.
struct JsonHelper;

impl handlebars::HelperDef for JsonHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &handlebars::Helper<'rc>,
        _: &'reg handlebars::Handlebars<'reg>,
        _: &'rc handlebars::Context,
        _: &mut handlebars::RenderContext<'reg, 'rc>,
    ) -> Result<handlebars::ScopedJson<'rc>, handlebars::RenderError> {
        let Some(value) = h.param(0) else {
            return Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
                "null".to_owned(),
            )));
        };
        let rendered = serde_json::to_string(value.value()).map_err(|err| {
            handlebars::RenderErrorReason::Other(format!("json helper failed: {err}"))
        })?;
        Ok(handlebars::ScopedJson::Derived(serde_json::Value::String(
            rendered,
        )))
    }
}

fn validate_osc1337_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("must not be empty".to_owned());
    }
    if name.len() > MAX_OSC1337_NAME_LEN {
        return Err(format!(
            "must be at most {MAX_OSC1337_NAME_LEN} bytes, got {}",
            name.len()
        ));
    }
    for ch in name.chars() {
        if !ch.is_ascii() {
            return Err("must contain printable ASCII only".to_owned());
        }
        if ch.is_ascii_control() || ch == '=' {
            return Err("must not contain '=', BEL/ESC, or control characters".to_owned());
        }
    }
    Ok(())
}

fn validate_rendered_value_len(kind: &str, value: &str, max_len: usize) -> Result<(), String> {
    if value.len() > max_len {
        return Err(format!(
            "{kind} rendered value must be at most {max_len} bytes, got {}",
            value.len()
        ));
    }
    Ok(())
}

/// True when `event` belongs to a side conversation spawned by an
/// extension (`PromptOriginator::Extension`). Side conversations
/// share the bus with the user's interactive turn; this extension
/// must skip them so sub-agent activity (e.g. an `agent_start` sub-task
/// or this extension's own idle-summarizer query) doesn't fire
/// chimes or perturb the idle timer.
fn is_sub_agent_event(event: &Event) -> bool {
    match event {
        Event::ProviderPromptSubmitted(s) => !s.originator.is_user(),
        Event::ProviderResponseUpdated(u) => !u.originator.is_user(),
        Event::ProviderResponseFinished(f) => !f.originator.is_user(),
        Event::AgentPromptSubmitted(p) => !p.originator.is_user(),
        Event::AgentPromptCreated(p) => !p.originator.is_user(),
        Event::AgentPromptStarted(p) => !p.originator.is_user(),
        _ => false,
    }
}

/// Borrowed data needed to render and emit one configured idle hook.
struct IdleHookEmission<'a> {
    /// Template hook name to expose as `hook`.
    hook: NotificationHook,
    /// Configured idle hook whose actions should be emitted.
    config: &'a IdleHookConfig,
    /// Agent id that supplies `agent.id` in templates.
    agent_id: &'a tau_proto::AgentId,
    /// Agent display name that supplies `agent.name` in templates.
    agent_name: &'a str,
    /// Captured user prompt that supplies `turn.user_prompt`.
    user_prompt: &'a str,
    /// Captured assistant response that supplies `turn.agent_response`.
    agent_response: &'a str,
    /// Optional summary text that supplies `turn.agent_summary`.
    agent_summary: &'a str,
}

fn emit_idle_hook(
    handle: &ClientHandle,
    emission: IdleHookEmission<'_>,
) -> Result<(), Box<dyn Error>> {
    let ctx = template_context(
        emission.hook,
        emission.agent_id,
        emission.agent_name,
        emission.user_prompt,
        emission.agent_response,
        emission.agent_summary,
    );
    emit_hook(handle, &emission.config.hook, &ctx)?;
    Ok(())
}

fn spawn_command(command_template: &[String], ctx: &TemplateContext<'_>) {
    if command_template.is_empty() {
        tracing::warn!(target: LOG_TARGET, "hook command is set but empty; ignoring");
        return;
    }
    let mut argv = Vec::with_capacity(command_template.len());
    for part in command_template {
        match render_template(part, ctx) {
            Ok(rendered) => {
                if let Err(_message) = validate_rendered_value_len(
                    "command argv element",
                    &rendered,
                    MAX_COMMAND_ARG_LEN,
                ) {
                    tracing::warn!(
                        target: LOG_TARGET,
                        arg_len = rendered.len(),
                        "skipping notification command with oversized argument",
                    );
                    return;
                }
                argv.push(rendered);
            }
            Err(_e) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    "failed to render notification command template",
                );
                return;
            }
        }
    }
    std::thread::spawn(move || {
        let program = &argv[0];
        let mut command = Command::new(program);
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match command.status() {
            Ok(status) if !status.success() => {
                tracing::warn!(
                    target: LOG_TARGET,
                    "notification command exited non-zero",
                );
            }
            Err(_e) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    "notification command failed",
                );
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests;
