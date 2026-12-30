use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::Duration;

use clap::builder::{PathBufValueParser, TypedValueParser};
use clap::{Args, Parser, Subcommand, ValueEnum};
use tau_proto::SessionId;
use tau_session_inspect::default_session_id;

use crate::cli_timeout::{DEFAULT_RESPONSE_TIMEOUT, parse_timeout};

#[cfg(test)]
mod tests;

#[derive(Parser)]
#[command(
    name = "tau",
    about = "Unix-native LLM agent harness",
    disable_version_flag = true
)]
pub struct Cli {
    /// Print version, build revision, and build date.
    #[arg(short = 'V', long = "version", global = true)]
    pub version: bool,

    #[command(flatten)]
    pub harness: HarnessArgs,

    #[command(flatten)]
    pub run: RunArgs,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Args)]
pub struct HarnessArgs {
    #[command(flatten)]
    pub role_overrides: RoleOverrideArgs,

    #[command(flatten)]
    pub extension_overrides: ExtensionOverrideArgs,

    /// Select the startup/rendered role (defaults to main, then role ordering).
    #[arg(short = 'r', long = "role")]
    pub role: Option<String>,

    /// Select comma-separated configuration profiles before CLI overrides.
    #[arg(long = "profile", value_name = "PROFILE")]
    pub profile: Option<String>,

    /// Use one harness YAML file over built-ins, skipping discovery and
    /// profiles. Otherwise uses TAU_HARNESS_CONFIG_FILE, if set.
    #[arg(long, global = true, value_name = "PATH")]
    pub harness_config_file: Option<PathBuf>,

    /// Use this directory for layered Tau configuration instead of
    /// TAU_HARNESS_CONFIG_DIR or the default XDG config location.
    #[arg(long, global = true, value_name = "DIR")]
    pub harness_config_dir: Option<PathBuf>,

    /// Use this directory for durable Tau state instead of
    /// TAU_HARNESS_STATE_DIR or the default XDG state location.
    #[arg(long, global = true, value_name = "DIR")]
    pub harness_state_dir: Option<PathBuf>,

    /// Use this directory for Tau caches instead of TAU_HARNESS_CACHE_DIR or
    /// the default XDG cache location.
    #[arg(long, global = true, value_name = "DIR")]
    pub harness_cache_dir: Option<PathBuf>,

    /// Use this directory for live harness discovery and sockets instead of
    /// TAU_HARNESS_RUNTIME_DIR or the default runtime location.
    /// An existing directory must be owned by you and have mode 0700.
    #[arg(long, global = true, value_name = "DIR")]
    pub harness_runtime_dir: Option<PathBuf>,

    /// Add a user discovery root to the harness (repeatable).
    ///
    /// Also reads the TAU_AGENTS_DIRS path list. Each root may contain
    /// AGENTS.md instructions and a skills/ directory.
    #[arg(long = "agents-dir", value_name = "PATH")]
    pub extra_agents_dirs: Vec<PathBuf>,

    /// Override one harness config key after all config files are loaded.
    #[arg(
        long = "harness-config",
        value_name = "KEY=VALUE",
        require_equals = true
    )]
    pub harness_config: Vec<tau_config::settings::HarnessConfigCliOverride>,

    /// Override one provider alias for this harness startup.
    ///
    /// `TAU_PROVIDER_ALIASES` supplies a JSON object of lower-precedence
    /// environment overrides.
    #[arg(long = "provider-alias", value_name = "FROM=TO")]
    pub provider_alias: Vec<tau_config::settings::ProviderAliasCliOverride>,

    /// Override one exact model-name alias for this harness startup.
    ///
    /// `TAU_MODEL_ALIASES` supplies a JSON object of lower-precedence
    /// environment overrides.
    #[arg(long = "model-alias", value_name = "FROM=TO")]
    pub model_alias: Vec<tau_config::settings::ModelAliasCliOverride>,
}

#[derive(Args)]
pub struct RoleOverrideArgs {
    /// Enable a configured role after all config files are loaded.
    #[arg(long = "enable-role")]
    pub enable_role: Vec<String>,

    /// Disable a configured role after all config files are loaded.
    #[arg(long = "disable-role")]
    pub disable_role: Vec<String>,

    /// Disable every configured role before later CLI role overrides.
    #[arg(long = "disable-roles-all", action = clap::ArgAction::Count)]
    pub disable_roles_all: u8,
}

#[derive(Args)]
pub struct ExtensionOverrideArgs {
    /// Enable non-test configured extensions before later CLI extension
    /// overrides. The built-in test-dummy fixture still requires explicit
    /// `--enable-extension test-dummy`.
    #[arg(long = "enable-extensions-all", action = clap::ArgAction::Count)]
    pub enable_extensions_all: u8,

    /// Disable every configured extension before later CLI extension overrides.
    #[arg(long = "disable-extensions-all", action = clap::ArgAction::Count)]
    pub disable_extensions_all: u8,

    /// Enable a configured extension after all config files are loaded.
    ///
    /// `TAU_ENABLE_EXTENSIONS=NAME[,NAME...]` additively enables exact
    /// configured names before ordered CLI overrides. Space/tab around
    /// names is allowed; malformed or unknown names fail startup. CLI
    /// enable/disable flags win.
    #[arg(long = "enable-extension")]
    pub enable_extension: Vec<String>,

    /// Disable a configured extension after all config files are loaded.
    #[arg(long = "disable-extension")]
    pub disable_extension: Vec<String>,
}

#[derive(Args)]
/// Options shared by new, attach, and resume session startup.
pub struct RunArgs {
    /// Deprecated legacy extension config path; use `--harness-config`
    /// overrides instead.
    #[arg(long, hide = true)]
    pub config: Option<PathBuf>,

    /// Read one prompt from stdin, submit it, print final output, and exit.
    ///
    /// Answers go to stdout; reasoning, headers, and errors go to stderr.
    /// Each destination's terminal state is checked independently, and dynamic
    /// bodies are sanitized only when that destination is a terminal. Pipes and
    /// files retain semantic UTF-8 bytes and existing framing.
    #[arg(long = "prompt-stdin")]
    pub prompt_stdin: bool,

    /// Run without writing session membership, session metadata, session debug
    /// events, per-session logs, session-scoped extension data, or the terminal
    /// UI log to disk.
    ///
    /// Agent transcripts, provider state, credentials, user/cache extension
    /// data, runtime sockets, and configuration state keep their normal
    /// persistence behavior.
    #[arg(long)]
    pub ephemeral: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Manage cross-host sharing identities offline.
    Share {
        #[command(subcommand)]
        command: ShareCommand,
    },
    /// Access known local or shared blobs.
    Blob {
        #[command(subcommand)]
        command: BlobCommand,
    },
    /// Deliver a message to a running agent or session without starting a CLI
    /// agent.
    Message {
        /// Agent id, `&session-id`, or `[&]session-id/[@]agent-id`.
        recipient: String,
        /// Literal message; omit to read UTF-8 stdin through EOF.
        message: Option<String>,
        /// Wait for exactly one final response; stdout contains only it.
        #[arg(long)]
        wait_response: bool,
        /// Deadline with --wait-response, including input and delivery.
        ///
        /// Use a positive duration in ms, s, m, or h; bare numbers are seconds.
        #[arg(
            long,
            requires = "wait_response",
            default_value = DEFAULT_RESPONSE_TIMEOUT,
            value_parser = parse_timeout,
        )]
        timeout: Duration,
        /// Require a JSON reply matching this schema; allow two corrections.
        #[arg(long, requires = "wait_response", value_name = "FILE")]
        require_response_schema: Option<PathBuf>,
    },
    /// Run an interactive agent session.
    ///
    /// `tau` spawns a new harness daemon and attaches for this process.
    #[command(hide = true)]
    Run(RunArgs),

    /// Run one literal prompt in a fresh session without a terminal UI.
    Exec(crate::exec::ExecArgs),

    /// Attach to a running session without taking daemon ownership.
    Attach {
        /// Running session id; omit to choose interactively.
        session: Option<SessionId>,
    },

    /// Resume a persisted session in a new harness daemon.
    Resume {
        /// Persisted session id; omission auto-selects the sole unlocked
        /// target, otherwise shows the eligible-session picker.
        session: Option<SessionId>,
    },

    /// Serve one fixed session in the foreground without an initial UI.
    Serve {
        /// Exact session id to create or resume. With --create, omission uses
        /// the ordinary project-basename session allocator.
        #[arg(long, required_unless_present = "create")]
        session: Option<SessionId>,

        /// Add a user AGENTS.md and skills/ discovery root (repeatable).
        #[arg(long = "agents-dir", value_name = "PATH")]
        extra_agents_dirs: Vec<PathBuf>,

        /// Write one flushed JSON line containing session_id and canonical
        /// project_root to stdout after readiness (at most 64 KiB).
        #[arg(long)]
        ready_json: bool,

        /// Require the session directory to be completely absent, then create
        /// it.
        #[arg(
            long,
            required_unless_present_any = ["existing", "create_or_existing"],
            conflicts_with_all = ["existing", "create_or_existing"]
        )]
        create: bool,

        /// Require and strictly resume valid existing session state.
        #[arg(
            long,
            required_unless_present_any = ["create", "create_or_existing"],
            conflicts_with_all = ["create", "create_or_existing"]
        )]
        existing: bool,

        /// Resume valid existing state or atomically create an absent session.
        #[arg(
            long,
            required_unless_present_any = ["create", "existing"],
            conflicts_with_all = ["create", "existing"]
        )]
        create_or_existing: bool,

        /// Discard this session on startup if its journals are unmarked legacy
        /// or were created by an older wire-protocol major. Preserves shared
        /// agents.
        #[arg(long, requires = "create_or_existing", conflicts_with_all = ["create", "existing"])]
        reset_incompatible_session: bool,

        /// Read one literal bootstrap prompt from this UTF-8 file after
        /// startup.
        ///
        /// `-` reads stdin through EOF once. The paired bootstrap id makes this
        /// submission durable and at-most-once across restarts.
        #[arg(
            long = "bootstrap-prompt-file",
            value_name = "PATH",
            requires = "bootstrap_id"
        )]
        bootstrap_prompt_file: Option<PathBuf>,

        /// Durable bootstrap generation id.
        #[arg(
            long = "bootstrap-id",
            value_name = "ID",
            requires = "bootstrap_prompt_file"
        )]
        bootstrap_id: Option<tau_harness::BootstrapId>,

        /// Mirror framed, escaped extension stderr to this process's stderr.
        ///
        /// Private per-session extension log files remain authoritative. Custom
        /// extension stderr is unredacted and may reach a wider journal
        /// audience.
        #[arg(long)]
        mirror_extension_stderr: bool,
    },

    /// Inspect sessions.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },

    /// Inspect agents.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },

    /// Copy sample config files to ~/.config/tau/
    Init {
        /// Overwrite existing config files
        #[arg(long)]
        force: bool,
    },

    /// Manage LLM providers (add, remove, list)
    Provider {
        /// Subcommand and arguments (e.g. `add`, `remove <name>`, `list`)
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },

    /// Developer-only commands.
    #[command(hide = true, hide_possible_values = true)]
    Dev {
        #[command(subcommand)]
        command: DevCommand,
    },

    /// Run a bundled Tau component as a standalone process.
    ///
    /// Bundled extensions are components too, but not every component is an
    /// extension; for example, the harness is a component.
    Component {
        /// Component name (harness or a bundled extension such as ext-shell,
        /// ext-provider-builtin, ext-websearch,
        /// ext-std-notifications, or ext-test-dummy)
        name: String,

        /// Add a user AGENTS.md and skills/ discovery root (harness only;
        /// repeatable).
        #[arg(long = "agents-dir", value_name = "PATH")]
        extra_agents_dirs: Vec<PathBuf>,

        /// Use stdin/stdout as the initial UI connection before starting
        /// harness extensions. Only valid with `tau component harness`.
        #[arg(long, hide = true)]
        initial_ui_stdio: bool,
    },
}

/// Commands for working with known blobs.
#[derive(Subcommand)]
pub enum BlobCommand {
    /// Stage a verified original and print its absolute local file path.
    Download {
        /// Blob URI in the form tau-blob:<24 lowercase hex digits>.
        #[arg(value_parser = crate::blob_download::parse_uri)]
        uri: tau_proto::BlobKey,
    },
}

#[derive(Subcommand)]
pub enum SessionCommand {
    /// Check one session in an offline snapshot, optionally staging a private
    /// copy.
    Stage {
        /// Exact durable session identifier to preserve.
        #[arg(long)]
        session: tau_proto::SessionId,
        /// Quiescent state root containing sessions/, agents/ and blobs/.
        #[arg(long)]
        source: PathBuf,
        /// New state root outside the source. Omit for a read-only dry run.
        #[arg(long)]
        destination: Option<PathBuf>,
        /// Additional required bare blob key (repeat for free-form references).
        #[arg(long)]
        extra_blob: Vec<tau_proto::BlobKey>,
    },
    /// Inspect durable cache accounting and private capture coverage offline.
    Cache(SessionCacheArgs),
    /// Gracefully shut down one or more exact running sessions.
    Kill {
        /// Exact session identifiers to shut down, attempted in order even if
        /// one fails
        #[arg(required = true, num_args = 1..)]
        session_ids: Vec<tau_proto::SessionId>,
    },
    /// List currently running sessions.
    List(SessionListArgs),

    /// Show a single session's history.
    Show {
        /// Session identifier
        #[arg(
            long,
            default_value_t = tau_proto::SessionId::parse(default_session_id())
                .expect("configured default session id must be valid")
        )]
        session_id: tau_proto::SessionId,

        /// Path to per-session storage root (`<state-dir>/sessions/`)
        #[arg(long)]
        sessions_dir: Option<PathBuf>,
    },

    /// Print exact durable activity accounting for one session as TOON.
    Stats {
        /// Session identifier to account.
        #[arg(long)]
        session: tau_proto::SessionId,

        /// Path to per-session storage root (`<state-dir>/sessions/`).
        #[arg(long)]
        sessions_dir: Option<PathBuf>,
    },
}

/// Output and exact-directory filters for `tau session list`.
#[derive(Args, Clone, Debug, Default)]
pub struct SessionListArgs {
    /// List only harnesses whose canonical startup root is this directory.
    #[arg(long, value_name = "DIR", value_parser = PathBufValueParser::new().try_map(canonicalize_directory))]
    pub dir: Option<PathBuf>,

    /// Emit one JSON array with session id and canonical project root fields.
    #[arg(long)]
    pub json: bool,
}

/// Canonicalizes one existing directory during CLI parsing.
fn parse_canonical_directory(value: &str) -> Result<PathBuf, String> {
    canonicalize_directory(PathBuf::from(value))
}

fn canonicalize_directory(value: PathBuf) -> Result<PathBuf, String> {
    let canonical = value
        .canonicalize()
        .map_err(|error| format!("cannot access directory `{}`: {error}", value.display()))?;
    if !canonical.is_dir() {
        return Err(format!("path is not a directory: `{}`", value.display()));
    }
    Ok(canonical)
}

#[derive(Subcommand)]
pub enum AgentCommand {
    /// Inspect durable cache accounting and private capture coverage offline.
    Cache(AgentCacheArgs),
    /// Export a durable agent artifact for offline use.
    Export(AgentExportArgs),
    /// List agents known to a running session.
    List(AgentListArgs),
    /// Unload one idle saved agent without deleting its transcript or session
    /// history.
    ///
    /// Only durable agents are supported. After the request is sent, timeout or
    /// disconnect is indeterminate; retrying the same session and agent is
    /// safe.
    Unload(AgentMembershipArgs),
    /// Restore a completed delegate from this running session's history.
    /// Reload does not restore watches or VM state. Overdue timers may fire.
    Load(AgentMembershipArgs),
    /// Project a validated durable agent snapshot (defaults to compact TOON
    /// lite).
    Trace(AgentTraceArgs),
}

/// Options for `tau agent export`.
#[derive(Args, Clone)]
pub struct AgentExportArgs {
    /// Artifact to export.
    #[command(subcommand)]
    pub command: AgentExportCommand,
}

/// Durable agent artifacts available for export.
#[derive(Subcommand, Clone)]
pub enum AgentExportCommand {
    /// Export user prompts and agent responses from the selected branch.
    Chat(AgentExportChatArgs),
}

/// Options for `tau agent export chat`.
#[derive(Args, Clone)]
#[command(
    long_about = "Export user prompts and agent responses from the selected branch.\n\nDefaults to Markdown when AI_AGENT is unset, empty, or set to 0, false, no, or off (case-insensitive); otherwise defaults to TOON."
)]
pub struct AgentExportChatArgs {
    /// Durable agent journal to export.
    pub agent_id: tau_proto::AgentId,
    /// Emit strict TOON regardless of AI_AGENT.
    #[arg(long, conflicts_with = "markdown")]
    pub toons: bool,
    /// Emit Markdown regardless of AI_AGENT.
    #[arg(long, conflicts_with = "toons")]
    pub markdown: bool,
    /// Durable agent journal root.
    #[arg(long)]
    pub agents_dir: Option<PathBuf>,
}

impl AgentExportChatArgs {
    /// Resolves the output format, giving explicit flags precedence over the
    /// environment hint.
    pub(crate) fn use_toon(&self, ai_agent: Option<&OsStr>) -> bool {
        self.toons
            || (!self.markdown
                && ai_agent.is_some_and(|value| {
                    !["", "0", "false", "no", "off"]
                        .iter()
                        .any(|disabled| value.eq_ignore_ascii_case(OsStr::new(disabled)))
                }))
    }
}

/// Offline cache report options shared by agent and session scopes.
#[derive(Args, Clone)]
pub struct CacheArgs {
    /// Emit a compact summary or internal version-zero JSON Lines.
    #[arg(long, value_enum, default_value_t)]
    pub format: CacheFormat,
    /// Restrict canonical responses to this exact local prompt.
    #[arg(long)]
    pub prompt: Option<tau_proto::AgentPromptId>,
    /// Include observations at or after this absolute RFC3339 timestamp.
    #[arg(long, value_parser = parse_cache_rfc3339)]
    pub since: Option<time::OffsetDateTime>,
    /// Include observations at or before this absolute RFC3339 timestamp.
    #[arg(long, value_parser = parse_cache_rfc3339)]
    pub until: Option<time::OffsetDateTime>,
    /// Restrict evidence to this exact configured or effective model.
    #[arg(long)]
    pub model: Option<String>,
    /// Restrict evidence to one closed provider operation.
    #[arg(long, value_enum)]
    pub operation: Option<CacheOperation>,
    /// Restrict evidence to one logical/provider attempt ordinal.
    #[arg(long)]
    pub attempt: Option<u64>,
    /// Exclude exact comparisons without a proven captured response-chain edge.
    #[arg(long)]
    pub require_exact_chain: bool,
    /// Geometry grouping dimensions, as a comma-separated list.
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "model,backend,controls"
    )]
    pub group_by: Vec<CacheGroup>,
    /// Select summary, attribution, continuity, geometry, or gap evidence.
    #[arg(long, value_enum, default_value_t)]
    pub view: CacheView,
    /// Existing Tau state root; inspection never creates it.
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    /// Inclusive compressed byte limit per capture.
    #[arg(long, default_value_t = 16 * 1024 * 1024)]
    pub max_compressed_bytes: u64,
    /// Inclusive decompressed byte limit per capture.
    #[arg(long, default_value_t = 64 * 1024 * 1024)]
    pub max_decompressed_bytes: u64,
    /// Inclusive cumulative decompressed capture bytes.
    #[arg(long, default_value_t = 1024 * 1024 * 1024)]
    pub max_total_bytes: u64,
    /// Capture parser and report working-memory budget in bytes.
    #[arg(long, default_value_t = 512 * 1024 * 1024)]
    pub max_memory_bytes: u64,
    /// Replace one disposable owner-private index for later comparisons.
    #[arg(long, value_name = "PATH")]
    pub index: Option<PathBuf>,
}

/// Closed cache operation accepted by offline selection.
#[derive(Clone, Copy, ValueEnum)]
pub enum CacheOperation {
    /// Ordinary provider inference.
    Inference,
    /// Provider-backed standalone compaction.
    StandaloneCompaction,
    /// Provider cache refresh or prewarm work.
    CacheRefresh,
}

/// Closed empirical geometry grouping dimension.
#[derive(Clone, Copy, ValueEnum)]
pub enum CacheGroup {
    /// Effective provider model.
    Model,
    /// Backend adapter and transport.
    Backend,
    /// Reasoning, tool, tier, and cache controls.
    Controls,
}

/// Validates the original inclusive interval before projecting it to whole
/// microseconds, the resolution at which cache observations are recorded.
pub(crate) fn cache_time_range(
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
) -> Result<tau_session_inspect::CacheTimeRange, crate::CliError> {
    use tau_session_inspect::CacheTimeRange;

    let since = since.map(time::OffsetDateTime::unix_timestamp_nanos);
    let until = until.map(time::OffsetDateTime::unix_timestamp_nanos);

    if since.zip(until).is_some_and(|(since, until)| since > until) {
        return Err(crate::CliError::CacheReversedTimeRange);
    }
    let to_micros = |nanos| u64::try_from(nanos).map_err(|_| crate::CliError::CacheInvalid);
    let since = since
        .map(|nanos| to_micros((nanos + 999) / 1_000))
        .transpose()?;
    let until = until.map(|nanos| to_micros(nanos / 1_000)).transpose()?;
    if since.zip(until).is_some_and(|(since, until)| since > until) {
        Ok(CacheTimeRange::Empty)
    } else {
        Ok(CacheTimeRange::Inclusive { since, until })
    }
}

/// Parses one nonnegative absolute RFC3339 timestamp at nanosecond precision.
fn parse_cache_rfc3339(value: &str) -> Result<time::OffsetDateTime, String> {
    use time::format_description::well_known::Rfc3339;

    let timestamp = time::OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|error| format!("must be an absolute RFC3339 timestamp: {error}"))?;
    if timestamp.unix_timestamp_nanos() < 0 {
        return Err("timestamp must not precede the Unix epoch".to_owned());
    }
    Ok(timestamp)
}

/// Offline cache evidence projection.
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum CacheView {
    /// Canonical accounting and overall capture coverage.
    #[default]
    Summary,
    /// Provider-reported per-item attribution evidence.
    Attribution,
    /// Attempt, dispatch, anchor, connection, and repair facts.
    Continuity,
    /// Empirical reported-token distributions by scalar regime.
    Geometry,
    /// Encountered evidence gaps only.
    Gaps,
}

/// Available first-delivery content-free cache report encodings.
#[derive(Clone, Copy, Default, ValueEnum)]
pub enum CacheFormat {
    /// Counts and explicit evidence gaps.
    #[default]
    Summary,
    /// Canonical per-response facts, recorded costs, and coverage.
    Jsonl,
}

/// Offline cache inspection rooted at one durable agent.
#[derive(Args, Clone)]
pub struct AgentCacheArgs {
    /// Existing durable agent identity.
    pub agent_id: tau_proto::AgentId,
    /// Include authenticated creator descendants recursively.
    #[arg(long)]
    pub include_descendants: bool,
    /// Shared read-only report controls.
    #[command(flatten)]
    pub options: CacheArgs,
}

/// Offline cache inspection of durable session membership.
#[derive(Args, Clone)]
pub struct SessionCacheArgs {
    /// Existing durable session identity.
    pub session_id: tau_proto::SessionId,
    /// Shared read-only report controls.
    #[command(flatten)]
    pub options: CacheArgs,
}

/// Shared arguments for saved-agent membership commands.
#[derive(Args, Clone)]
pub struct AgentMembershipArgs {
    /// Running session to mutate.
    pub session_id: SessionId,
    /// Saved agent identity.
    pub agent_id: tau_proto::AgentId,
}

/// Options for `tau agent trace`.
#[derive(Args, Clone)]
pub struct AgentTraceArgs {
    /// Durable agent journal to export.
    pub agent_id: tau_proto::AgentId,

    /// Recursively include agents created by the requested workflow.
    #[arg(long)]
    pub include_descendants: bool,

    /// Machine-readable export format.
    #[arg(long, value_enum, default_value_t)]
    pub format: AgentTraceFormat,

    /// Compact semantic text and tool-output detail.
    #[arg(long, value_enum, default_value_t)]
    pub mode: AgentTraceMode,

    /// Durable agent journal root.
    #[arg(long)]
    pub agents_dir: Option<PathBuf>,
}

/// Machine-readable agent trace export format.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum AgentTraceFormat {
    /// Complete canonical Tau JSON Lines.
    TauJsonl,
    /// Lossy OTLP/OpenInference JSON visualization adapter.
    OtlpJson,
    /// Compact assistant, message, reasoning, and tool-call timeline as JSON
    /// Lines.
    AgentToolsJsonl,
    /// Compact assistant, message, reasoning, and tool-call timeline as TOON.
    #[default]
    AgentToolsToon,
    /// Content-free provider, tool, wait, outer-turn, and compaction accounting
    /// as JSON Lines.
    AgentPerformanceJsonl,
    /// Content-free context input and successful compaction evidence as JSON
    /// Lines.
    AgentContextJsonl,
}

/// Content detail for compact semantic trace formats.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum AgentTraceMode {
    /// Report complete metrics and at most 4 KiB of each text/output item.
    #[default]
    Lite,
    /// Report metrics, complete semantic text, and all available terminal
    /// output.
    Full,
}

/// Filters for `tau agent list`.
#[derive(Args, Clone)]
pub struct AgentListArgs {
    /// Running session to query.
    pub session_id: SessionId,

    /// Include suspended live agents.
    #[arg(long)]
    pub include_suspended: bool,

    /// Include current unavailable agents and rows with missing, invalid, or
    /// unreadable creation facts.
    #[arg(long)]
    pub include_unavailable: bool,

    /// Include previously loaded and now-unloaded agents.
    #[arg(long)]
    pub include_unloaded: bool,

    /// Include every supported agent category.
    #[arg(long)]
    pub all: bool,
}

#[derive(Subcommand)]
pub enum DevCommand {
    /// Submit UI input to a running session. Prompts target its main agent.
    Send {
        /// Create a new agent for this prompt instead of addressing main.
        #[arg(short = 'r', long)]
        role: Option<String>,

        /// Running session identifier.
        session_id: SessionId,

        /// Line to submit. Wait for prompt admission to processing, not a
        /// response.
        #[arg(required = true, trailing_var_arg = true)]
        line: Vec<String>,
    },

    /// Dump the initial provider prompt using defaults. Use `dev print-prompt`
    /// for local config.
    DumpInitialPrompt {
        /// Output path.
        #[arg(long, default_value = "tmp/initial_prompt.txt")]
        out: PathBuf,

        /// Synthetic first user message.
        #[arg(long, default_value = "hello")]
        message: String,
    },

    /// Print the effective provider-visible prompt context.
    ///
    /// Configures ordinary extensions, initializes one fresh ephemeral agent,
    /// and waits boundedly for its context without calling a provider.
    /// Extensions retain ordinary persistent state access and side effects.
    /// Omitting `--role` uses the configured startup role.
    PrintPrompt {
        /// Include harness-injected AGENTS.md context.
        #[arg(long = "enable-agents-md", default_value_t = true, action = clap::ArgAction::Set)]
        enable_agents_md: bool,
    },

    /// Print only the rendered system prompt for a role.
    ///
    /// Uses a stable fake agent id as the explicit `agent_id` input for custom
    /// templates; the built-in template intentionally omits agent identity.
    PrintSystemPrompt,

    /// Print the effective tool definitions.
    ///
    /// Uses the same fresh ephemeral-agent lifecycle and effective model/tool
    /// snapshot as `print-prompt`, without calling a provider. Extensions
    /// retain ordinary persistent state access and side effects. Omitting
    /// `--role` uses the configured startup role.
    PrintTools,

    /// Print the advertised-skill portion of an initial discovery envelope.
    ///
    /// Uses the same fresh ephemeral-agent lifecycle and effective context
    /// snapshot as `print-prompt`, without calling a provider. Extensions
    /// retain ordinary persistent state access and side effects. Omitting
    /// `--role` uses the configured startup role. This previews a full initial
    /// snapshot, not the remaining delta in a running agent's context.
    PrintSkills {
        /// Start the preview harness and agent in DIR for project discovery.
        #[arg(long, value_name = "DIR", value_parser = parse_canonical_directory)]
        workdir: Option<PathBuf>,
        /// Envelope by default; markdown/json list all effective skills.
        #[arg(long, value_enum, default_value_t)]
        format: SkillOutputFormat,
    },

    /// Print the AGENTS.md portion of a full initial discovery envelope.
    ///
    /// Starts the ordinary ephemeral preview lifecycle without calling a model.
    /// Configured extensions retain their normal startup side effects.
    /// Uses the selected role and a full initial snapshot, not a running
    /// agent's delta.
    PrintAgentsMd {
        /// Start the preview harness and agent in DIR for project discovery.
        #[arg(long, value_name = "DIR", value_parser = parse_canonical_directory)]
        workdir: Option<PathBuf>,
    },

    /// Preview config-derived declarations from explicitly opted-in extensions.
    ///
    /// Does not start a harness, read extension state or credentials, or
    /// discover agent context. Unsupported or incomplete inventories exit
    /// unsuccessfully.
    PreviewDeclarations,

    /// Inspect or clear reports recorded by the standard papercut reporter.
    Papercut {
        /// Papercut operation to run.
        #[command(subcommand)]
        command: PapercutCommand,
    },

    /// Manage a manual Tau end-to-end session in a private tmux server.
    Tmux {
        /// Tmux helper action to run.
        #[command(subcommand)]
        command: DevTmuxCommand,
    },
}

/// Encodings supported by `tau dev print-skills`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum SkillOutputFormat {
    /// The advertised catalog portion of a full initial discovery envelope.
    #[default]
    Envelope,
    /// Human-readable inventory of all effective skills.
    Markdown,
    /// Machine-readable JSON array.
    Json,
}

/// Commands that inspect or clear the standard papercut reporter's records.
#[derive(Subcommand)]
pub enum PapercutCommand {
    /// List recorded papercut reports and their snapshot generation.
    List {
        /// Render the reports as copyable Markdown.
        #[arg(long)]
        markdown: bool,

        /// Tau state directory containing the standard reporter's records.
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },

    /// Archive the reviewed snapshot if it is still active.
    Clear {
        /// Snapshot generation printed by `list` for the same state directory.
        #[arg(long)]
        expected_generation: String,

        /// Tau state directory containing the standard reporter's records.
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
}

/// Hidden tmux helper subcommands for manual Tau end-to-end sessions.
#[derive(Subcommand)]
pub enum DevTmuxCommand {
    /// Start Tau in an isolated scratch environment inside tmux.
    Start(DevTmuxStartArgs),

    /// Capture the current tmux pane contents.
    Capture(DevTmuxTargetArgs),

    /// Send text to the tmux pane, followed by Enter by default.
    Send(DevTmuxSendArgs),

    /// Stop the private tmux server.
    Stop(DevTmuxStopArgs),
}

/// Shared tmux target arguments used by the manual E2E helper.
#[derive(Args)]
pub struct DevTmuxCommonArgs {
    /// Scratch root containing the tmux socket and isolated Tau environment.
    /// When omitted, `start` generates a fresh temporary root; target commands
    /// use the historical static fallback root.
    #[arg(long = "scratch-root", visible_alias = "root")]
    pub scratch_root: Option<PathBuf>,

    /// Private tmux session name.
    #[arg(long, default_value = "tau-e2e")]
    pub session: String,
}

/// Arguments for starting a new isolated Tau tmux session.
#[derive(Args)]
pub struct DevTmuxStartArgs {
    /// Shared tmux socket/session selection.
    #[command(flatten)]
    pub common: DevTmuxCommonArgs,

    /// Tau binary to run inside tmux.
    #[arg(long)]
    pub tau_bin: Option<PathBuf>,

    /// Working directory for Tau and core-shell.
    #[arg(long)]
    pub workdir: Option<PathBuf>,

    /// Initial tmux pane width.
    #[arg(long, default_value_t = 120)]
    pub width: u16,

    /// Initial tmux pane height.
    #[arg(long, default_value_t = 40)]
    pub height: u16,
}

/// Arguments that identify an existing Tau tmux session.
#[derive(Args)]
pub struct DevTmuxTargetArgs {
    /// Shared tmux socket/session selection.
    #[command(flatten)]
    pub common: DevTmuxCommonArgs,
}

/// Arguments for sending literal input to an existing Tau tmux session.
#[derive(Args)]
pub struct DevTmuxSendArgs {
    /// Existing tmux session to receive input.
    #[command(flatten)]
    pub target: DevTmuxTargetArgs,

    /// Do not send Enter after the text.
    #[arg(long)]
    pub no_enter: bool,

    /// Text to send literally to the Tau prompt.
    #[arg(required = true, trailing_var_arg = true)]
    pub text: Vec<String>,
}

/// Arguments for stopping an existing Tau tmux session.
#[derive(Args)]
pub struct DevTmuxStopArgs {
    /// Existing tmux session to stop.
    #[command(flatten)]
    pub target: DevTmuxTargetArgs,

    /// Remove the scratch root after stopping tmux.
    #[arg(long)]
    pub remove_scratch: bool,
}

/// Offline commands for provisioning sharing.
#[derive(Subcommand)]
pub enum ShareCommand {
    /// Print the public Iroh endpoint ID for an existing private seed.
    PublicId {
        /// Absolute path to the owner-only identity file.
        #[arg(long)]
        identity_file: PathBuf,
    },
}
