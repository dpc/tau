//! CLI entrypoint for tau: starts a harness daemon and connects as a
//! socket client for interactive chat.
//!
//! Component and local-execution boundaries are summarized in `ARCH-tau-cli`.
//! Transcript presentation follows `SPEC-tau-cli-transcript-styling`.

use std::ffi::OsString;

use tau_config::settings as path_tau_config_settings;
use tau_config::settings::HarnessConfigSource;

pub mod cli;

mod action_commands;
mod agent_activity;
mod agent_membership;
mod agent_navigation;
mod binding_commands;
mod blob_download;
mod blob_file;
mod chat;
mod cli_progress;
mod cli_timeout;
mod daemon;
mod debug_commands;
mod dev_tmux;
mod estimated_cost;
mod event_renderer;
mod exec;
mod kill_session;
mod line_output;
mod list_agents;
mod list_sessions;
mod markdown_render;
mod message;
mod message_fact_render;
mod output_length;
mod papercut;
mod peer_exit;
mod preview_declarations;
mod print_prompt;
mod print_skills;
mod print_tools;
mod prompt_history;
mod prompt_stdin;
mod provider_quota;
mod render_request;
mod renderer_handle;
mod send;
mod settings_registry;
mod shell_submission;
mod skill_commands;
mod terminal_text;
mod theme;
mod tool_render;
mod transcript_markers;
mod turn_stats_projection;
mod ui_client;
mod ui_commands;
mod ui_events;
mod ui_logging;
mod ui_prompt;
mod watch_activity;

use std::process::ExitCode;
use std::sync::{Mutex, MutexGuard};
use std::{fmt, io};

use tau_harness::SessionLaunchStatus;

use crate::chat::run_chat;
use crate::daemon::resolve_resume_session_id;

/// Single shared message for mutex-poison panics: every mutex in this
/// crate is held only for short, infallible critical sections, so poison
/// means another thread panicked mid-update and continuing is unsafe.
pub(crate) const MUTEX_POISONED: &str = "mutex poisoned";

/// Locks `mutex` and panics on poison. Centralizes the panic message so
/// individual call sites read as `let mut g = locked(&m);` instead of
/// repeating `.expect("... mutex poisoned")` everywhere.
pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect(MUTEX_POISONED)
}

mod built_info;

const STARTUP_PUNS: &[&str] = &[
    "Tau is like Pi, but twice as much.",
    "A whole new angle on coding agents.",
    "Tau day is every day if you care about circles enough.",
    "Come for the agent, stay for the circumference discourse.",
    "Tau is the irrational choice for rational Unix hackers.",
    "Small tools, loosely joined — that’s the Tau of Unix.",
    "In Tau, what goes around comes around over stdio.",
    "We’ve come full τurn.",
    "Tau keeps the loop tight and the pipes honest.",
    "Every extension gets its turn in Tau.",
    "Tau speaks fluent stdio with a circular accent.",
    "Agents, tools, sockets, loops: a well-rounded lineup.",
    "Ready, set, Tau!",
    "Tau day to code.",
    "Tau-tau control.",
    "Tau-tally operational.",
    "Tau much power in one terminal.",
    "Tau infinity and beyond.",
    "Tau the line between human and agent.",
    "Tau’s what I’m talking about.",
    "One shell to Tau them all.",
    "Tau-powered, Unix-native.",
    "Complete revolution.",
    "Wrapping around nicely.",
    "Continuous on S¹, probably.",
    "Cohomology remains left as exercise.",
];

pub(crate) fn random_startup_pun() -> &'static str {
    use rand::Rng;
    let idx = rand::thread_rng().gen_range(0..STARTUP_PUNS.len());
    STARTUP_PUNS[idx]
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors returned by the CLI.
#[derive(Debug)]
pub enum CliError {
    /// Offline cache analysis produced useful output with missing evidence.
    CachePartial,
    /// Offline cache invocation or required schema could not be inspected.
    CacheInvalid,
    Io(io::Error),
    Encode(tau_proto::EncodeError),
    Harness(tau_harness::HarnessError),
    Inspect(tau_session_inspect::InspectError),
    DaemonExited(String),
    NoRunningDaemon,
    Participant(String),
    PromptStdin(PromptStdinError),
    /// Non-interactive execution failed at a machine-readable boundary.
    Exec(exec::ExecError),
    SessionNotFound(String),
    /// The attachment stopped because terminal foreground ownership is
    /// unconfirmed.
    ForegroundOwnershipUnconfirmed {
        /// Complete failure message retained for non-terminal callers.
        message: String,
        /// Bounded private restoration diagnostic written by persistent UIs.
        diagnostic: tau_cli_term::ForegroundRestorationDiagnostic,
    },
    /// The attachment stopped after its first reported terminal output failure
    /// or because it could not resume the terminal after unconfirmed detach.
    TerminalOutputFailed(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CachePartial => f.write_str("cache analysis is partial; see report coverage"),
            Self::CacheInvalid => f.write_str("cache source unavailable, unsupported, or invalid; use a matching-build inspector and check the selected scope and limits"),
            Self::Io(source) => write!(f, "I/O error: {source}"),
            Self::Encode(source) => write!(f, "encode error: {source}"),
            Self::Harness(source) => write!(f, "harness error: {source}"),
            Self::Inspect(source) => write!(f, "inspect error: {source}"),
            Self::DaemonExited(msg) => write!(f, "harness daemon exited: {msg}"),
            Self::NoRunningDaemon => {
                f.write_str("no running session is available; start one with `tau`")
            }
            Self::Participant(msg) => write!(f, "participant error: {msg}"),
            Self::PromptStdin(error) => error.fmt(f),
            Self::Exec(error) => error.fmt(f),
            Self::SessionNotFound(id) => write!(f, "session not found: `{id}`"),
            Self::ForegroundOwnershipUnconfirmed { message, .. } => f.write_str(message),
            Self::TerminalOutputFailed(message) => f.write_str(message),
        }
    }
}

impl CliError {
    /// Distinguishes partial offline evidence from invalid invocation and
    /// ordinary failures.
    fn exit_code(&self) -> ExitCode {
        match self {
            Self::CachePartial => ExitCode::from(3),
            Self::CacheInvalid => ExitCode::from(2),
            _ => ExitCode::FAILURE,
        }
    }

    /// Returns whether the top-level CLI may write this failure to stderr.
    fn should_report_to_terminal(&self) -> bool {
        !matches!(
            self,
            Self::ForegroundOwnershipUnconfirmed { .. } | Self::TerminalOutputFailed(_)
        )
    }

    /// Reports the failure if possible without changing its exit status.
    fn report_exit(&self, mut stderr: impl std::io::Write) -> ExitCode {
        if self.should_report_to_terminal() {
            let _ = writeln!(stderr, "error: {self}");
        }
        self.exit_code()
    }
}

/// Terminal failure while admitting or executing a one-shot stdin prompt.
#[derive(Debug)]
pub enum PromptStdinError {
    /// The harness did not acknowledge create admission before its deadline.
    AdmissionTimeout {
        /// Admission deadline that elapsed.
        timeout: std::time::Duration,
    },
    /// The harness rejected the correlated create request.
    Rejected {
        /// Stable protocol rejection category.
        reason: tau_proto::UiCreateAgentRejection,
        /// Bounded harness-authored diagnostic.
        message: String,
    },
    /// The accepted initial prompt failed after create admission completed.
    PromptFailed {
        /// Lifecycle stage that failed.
        stage: tau_proto::AgentPromptFailureStage,
        /// Bounded harness-authored diagnostic.
        message: String,
    },
    /// The correlated provider execution reached an unsuccessful terminal.
    ExecutionFailed {
        /// Provider-authored or harness-classified user-facing diagnostic.
        message: String,
    },
}

impl fmt::Display for PromptStdinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AdmissionTimeout { timeout } => write!(
                f,
                "timed out after {}s waiting for create-agent admission",
                timeout.as_secs()
            ),
            Self::Rejected { reason, message } => {
                write!(f, "create-agent request failed ({}): {message}", reason)
            }
            Self::PromptFailed { stage, message } => {
                write!(f, "initial prompt failed ({}): {message}", stage)
            }
            Self::ExecutionFailed { message } => {
                write!(f, "initial prompt failed (execution): {message}")
            }
        }
    }
}

impl std::error::Error for PromptStdinError {}
impl std::error::Error for CliError {}

impl From<io::Error> for CliError {
    fn from(source: io::Error) -> Self {
        Self::Io(source)
    }
}

impl From<tau_harness::HarnessError> for CliError {
    fn from(source: tau_harness::HarnessError) -> Self {
        Self::Harness(source)
    }
}

impl From<tau_session_inspect::InspectError> for CliError {
    fn from(source: tau_session_inspect::InspectError) -> Self {
        Self::Inspect(source)
    }
}

// ---------------------------------------------------------------------------
// Build labels and version helpers (shared by chat banner, EventRenderer
// banner, and `tau --version`).
// ---------------------------------------------------------------------------

fn build_revision() -> String {
    tau_harness::version::build_revision()
}

fn build_last_modified() -> Option<String> {
    // Fall back to the locally-formatted `built` timestamp when the
    // harness can't produce a date (e.g. a `cargo build` outside of
    // Nix where the date placeholder is unpatched and the harness'
    // `built` snapshot only has the RFC2822 string).
    tau_harness::version::build_last_modified()
        .or_else(|| short_built_time(built_info::BUILT_TIME_UTC))
        .filter(|date| date != "1980-01-01 00:00")
}

fn short_built_time(time: &str) -> Option<String> {
    let input_format = time::macros::format_description!(
        "[weekday repr:short], [day padding:none] [month repr:short] [year] [hour]:[minute]:[second] [offset_hour sign:mandatory][offset_minute]"
    );
    let output_format = time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]");
    time::OffsetDateTime::parse(time, input_format)
        .ok()?
        .format(output_format)
        .ok()
}

pub(crate) fn build_label_parts() -> (String, String) {
    let version = format!("tau {}", env!("CARGO_PKG_VERSION"));
    let build = match build_last_modified() {
        Some(date) => format!("({}, {})", build_revision(), date),
        None => format!("({})", build_revision()),
    };
    (version, build)
}

fn version_label() -> String {
    let (version, build) = build_label_parts();
    format!("{version} {build}")
}

/// Build the two-line startup banner: logo + name/version/build on the
/// first line, logo continuation + random pun on the second.
pub(crate) fn build_banner(theme: &tau_themes::Theme) -> tau_cli_term::StyledText {
    use tau_themes::names;
    let logo = tau_cli_term::resolve::resolve(theme, names::BANNER_LOGO);
    let name = tau_cli_term::resolve::resolve(theme, names::BANNER_NAME);
    let version_style = tau_cli_term::resolve::resolve(theme, names::BANNER_VERSION);
    let build_style = tau_cli_term::resolve::resolve(theme, names::BANNER_BUILD);
    let pun_style = tau_cli_term::resolve::resolve(theme, names::BANNER_PUN);
    let pun = random_startup_pun();
    let (version, build) = build_label_parts();
    tau_cli_term::StyledText::from(vec![
        tau_cli_term::Span::new("▝▜▛▀ ", logo),
        tau_cli_term::Span::new("tau", name),
        tau_cli_term::Span::new(version.trim_start_matches("tau"), version_style),
        tau_cli_term::Span::new(" ", Default::default()),
        tau_cli_term::Span::new(build, build_style),
        tau_cli_term::Span::new("\n", Default::default()),
        tau_cli_term::Span::new(" ▐▙▖ ", logo),
        tau_cli_term::Span::new(pun, pun_style),
    ])
}

// ---------------------------------------------------------------------------
// Identity minting
// ---------------------------------------------------------------------------

/// Loads the effective startup configuration only when a new session needs an
/// ID.
fn mint_configured_session_id(
    dirs: &tau_config::settings::TauDirs,
    cwd: &std::path::Path,
    config_source: HarnessConfigSource<'_>,
    role_overrides: &[tau_config::settings::RoleCliOverride],
    overrides: &[tau_config::settings::HarnessConfigCliOverride],
) -> Result<tau_proto::SessionId, CliError> {
    let settings = tau_config::settings::load_harness_settings_with_source_and_cli_overrides_in(
        dirs,
        config_source,
        role_overrides,
        overrides,
    )
    .map_err(|error| CliError::Participant(error.to_string()))?;
    crate::daemon::mint_session_id(cwd, &settings.session_id_template)
}

fn validate_startup_settings(
    config_source: HarnessConfigSource<'_>,
    role: &[tau_config::settings::RoleCliOverride],
    extension: &[tau_config::settings::ExtensionCliOverride],
    harness_config: &[tau_config::settings::HarnessConfigCliOverride],
    extension_environment: Option<&[String]>,
) -> Result<(), CliError> {
    tau_harness::validate_cli_overrides_with_source(config_source, role, extension, harness_config)
        .map_err(|error| CliError::Participant(error.to_string()))?;
    if let Some(names) = extension_environment {
        tau_harness::validate_extension_environment_and_cli_overrides_with_source(
            config_source,
            names,
            extension,
            role,
            harness_config,
        )
        .map_err(|error| CliError::Participant(error.to_string()))?;
    }
    Ok(())
}

/// Builds auxiliary IDs of the form `<prefix>-<6 base36 chars>`.
pub(crate) fn mint_short_id(prefix: &str) -> String {
    use rand::distributions::Distribution;

    struct Base36;
    impl Distribution<char> for Base36 {
        fn sample<R: rand::Rng + ?Sized>(&self, rng: &mut R) -> char {
            let n: u8 = rng.gen_range(0..36);
            if n < 10 {
                (b'0' + n) as char
            } else {
                (b'a' + (n - 10)) as char
            }
        }
    }

    let suffix: String = Base36.sample_iter(rand::thread_rng()).take(6).collect();
    format!("{prefix}-{suffix}")
}

// ---------------------------------------------------------------------------
// `tau init`
// ---------------------------------------------------------------------------

const SAMPLE_CLI: &str = include_str!("../release-resources/cli.yaml");
const SAMPLE_HARNESS: &str = include_str!("../release-resources/harness.yaml");

fn run_init(force: bool) -> Result<(), CliError> {
    let Some(dir) = tau_config::settings::config_dir() else {
        return Err(CliError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "could not determine config directory",
        )));
    };
    std::fs::create_dir_all(&dir)?;

    let files = [("cli.yaml", SAMPLE_CLI), ("harness.yaml", SAMPLE_HARNESS)];

    for (name, content) in &files {
        let path = dir.join(name);
        if path.exists() && !force {
            eprintln!(
                "skip: {} (exists, use --force to overwrite)",
                path.display()
            );
        } else {
            std::fs::write(&path, content)?;
            eprintln!("wrote: {}", path.display());
        }
    }

    eprintln!("next: use `tau provider add` to log in to a hosted LLM provider");

    Ok(())
}

// ---------------------------------------------------------------------------
// Entrypoint
// ---------------------------------------------------------------------------

pub type ComponentRunner = fn() -> Result<(), Box<dyn std::error::Error>>;

fn parse_role_cli_overrides<I, S>(args: I) -> Vec<tau_config::settings::RoleCliOverride>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut overrides = Vec::new();
    let mut args = args.into_iter().map(Into::into);
    let _program = args.next();
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy();
        if arg == "--" {
            break;
        }
        if arg == "--disable-roles-all" {
            overrides.push(path_tau_config_settings::RoleCliOverride::DisableAll);
        } else if let Some(role) = arg.strip_prefix("--enable-role=") {
            overrides.push(path_tau_config_settings::RoleCliOverride::Enable(
                role.to_owned(),
            ));
        } else if arg == "--enable-role" {
            if let Some(role) = args.next() {
                overrides.push(path_tau_config_settings::RoleCliOverride::Enable(
                    role.to_string_lossy().into_owned(),
                ));
            }
        } else if let Some(role) = arg.strip_prefix("--disable-role=") {
            overrides.push(path_tau_config_settings::RoleCliOverride::Disable(
                role.to_owned(),
            ));
        } else if arg == "--disable-role"
            && let Some(role) = args.next()
        {
            overrides.push(path_tau_config_settings::RoleCliOverride::Disable(
                role.to_string_lossy().into_owned(),
            ));
        }
    }
    overrides
}

fn reject_harness_config_overrides(
    overrides: &[tau_config::settings::HarnessConfigCliOverride],
    command: &str,
) -> Result<(), CliError> {
    if overrides.is_empty() {
        return Ok(());
    }
    Err(CliError::Participant(format!(
        "--harness-config can only be used when starting a new harness instance; `{command}` cannot apply it to an existing or absent harness"
    )))
}

/// Tracks which public startup-only alias inputs the invocation supplied.
#[derive(Clone, Copy, Default)]
struct ModelReferenceAliasInputPresence {
    /// Whether `--provider-alias` was supplied.
    provider_flag: bool,
    /// Whether `--model-alias` was supplied.
    model_flag: bool,
    /// Whether `TAU_PROVIDER_ALIASES` was present.
    provider_environment: bool,
    /// Whether `TAU_MODEL_ALIASES` was present.
    model_environment: bool,
}

/// Rejects startup-only alias sources without misreporting them as generic
/// `--harness-config` input.
fn reject_model_reference_alias_inputs(
    presence: ModelReferenceAliasInputPresence,
    command: &str,
) -> Result<(), CliError> {
    let source = if presence.provider_flag {
        "--provider-alias"
    } else if presence.model_flag {
        "--model-alias"
    } else if presence.provider_environment {
        tau_config::settings::TAU_PROVIDER_ALIASES_ENV
    } else if presence.model_environment {
        tau_config::settings::TAU_MODEL_ALIASES_ENV
    } else {
        return Ok(());
    };
    Err(CliError::Participant(format!(
        "{source} can only be used when starting a new harness instance; `{command}` cannot apply it to an existing or absent harness"
    )))
}

fn validate_agent_trace_mode(
    format: cli::AgentTraceFormat,
    mode: cli::AgentTraceMode,
) -> Result<(), CliError> {
    if mode == cli::AgentTraceMode::Full
        && !matches!(
            format,
            cli::AgentTraceFormat::AgentToolsJsonl | cli::AgentTraceFormat::AgentToolsToon
        )
    {
        return Err(CliError::Participant(
            "`agent trace --mode full` requires `--format agent-tools-jsonl` or \
             `--format agent-tools-toon`"
                .to_owned(),
        ));
    }
    Ok(())
}

fn reject_dev_tmux_startup_overrides(
    profile: Option<&str>,
    startup_role: Option<&str>,
    role_cli_overrides: &[tau_config::settings::RoleCliOverride],
    extension_cli_overrides: &[tau_config::settings::ExtensionCliOverride],
    harness_config_overrides: &[tau_config::settings::HarnessConfigCliOverride],
) -> Result<(), CliError> {
    if profile.is_some() {
        return Err(CliError::Participant(
            "`tau dev tmux` cannot use a configuration profile because the outer helper must not load normal user harness config before spawning the scratch Tau".to_owned(),
        ));
    }
    if startup_role.is_some() {
        return Err(CliError::Participant(
            "`tau dev tmux` cannot use --role because the outer helper must not load normal user harness config before spawning the scratch Tau".to_owned(),
        ));
    }
    if !role_cli_overrides.is_empty() {
        return Err(CliError::Participant(
            "`tau dev tmux` cannot use role enable/disable overrides because the outer helper must not load normal user harness config before spawning the scratch Tau".to_owned(),
        ));
    }
    if !extension_cli_overrides.is_empty() {
        return Err(CliError::Participant(
            "`tau dev tmux` cannot use extension enable/disable overrides because the outer helper must not load normal user harness config before spawning the scratch Tau".to_owned(),
        ));
    }
    reject_harness_config_overrides(harness_config_overrides, "dev tmux")
}

fn reject_legacy_config_path(config: Option<&std::path::Path>) -> Result<(), CliError> {
    if let Some(path) = config {
        return Err(CliError::Participant(format!(
            "--config is no longer supported (got `{}`); use harness.yaml or --harness-config KEY=VALUE overrides",
            path.display()
        )));
    }
    Ok(())
}

fn reject_attach_startup_overrides(
    prompt_stdin: bool,
    profile_selected: bool,
    startup_role: Option<&str>,
    role_cli_overrides: &[tau_config::settings::RoleCliOverride],
    extension_cli_overrides: &[tau_config::settings::ExtensionCliOverride],
) -> Result<(), CliError> {
    if profile_selected {
        return Err(CliError::Participant(
            "`tau attach` cannot apply --profile to an already-running daemon".to_owned(),
        ));
    }
    if startup_role.is_some() && !prompt_stdin {
        return Err(CliError::Participant(
            "`tau attach` cannot apply --role to an already-running interactive daemon; use --prompt-stdin if you want --role for the submitted prompt".to_owned(),
        ));
    }
    if !role_cli_overrides.is_empty() {
        return Err(CliError::Participant(
            "`tau attach` cannot apply role enable/disable overrides to an already-running daemon"
                .to_owned(),
        ));
    }
    if !extension_cli_overrides.is_empty() {
        return Err(CliError::Participant(
            "`tau attach` cannot apply extension enable/disable overrides to an already-running daemon"
                .to_owned(),
        ));
    }
    Ok(())
}

fn reject_ephemeral_incompatible(
    ephemeral: bool,
    startup_mode: &StartupMode,
) -> Result<(), CliError> {
    if ephemeral {
        let command = match startup_mode {
            StartupMode::New => return Ok(()),
            StartupMode::Attach(_) => "attach",
            StartupMode::Resume(_) => "resume",
        };
        return Err(CliError::Participant(format!(
            "--ephemeral cannot be combined with `tau {command}`"
        )));
    }
    Ok(())
}

fn required_harness_role<'a>(role: Option<&'a str>, command: &str) -> Result<&'a str, CliError> {
    role.ok_or_else(|| CliError::Participant(format!("tau dev {command} requires --role <role>")))
}

fn parse_extension_cli_overrides<I, S>(args: I) -> Vec<tau_config::settings::ExtensionCliOverride>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut overrides = Vec::new();
    let mut args = args.into_iter().map(Into::into);
    let _program = args.next();
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy();
        if arg == "--" {
            break;
        }
        if arg == "--enable-extensions-all" {
            overrides.push(path_tau_config_settings::ExtensionCliOverride::EnableAll);
        } else if arg == "--disable-extensions-all" {
            overrides.push(path_tau_config_settings::ExtensionCliOverride::DisableAll);
        } else if let Some(extension) = arg.strip_prefix("--enable-extension=") {
            overrides.push(path_tau_config_settings::ExtensionCliOverride::Enable(
                extension.to_owned(),
            ));
        } else if arg == "--enable-extension" {
            if let Some(extension) = args.next() {
                overrides.push(path_tau_config_settings::ExtensionCliOverride::Enable(
                    extension.to_string_lossy().into_owned(),
                ));
            }
        } else if let Some(extension) = arg.strip_prefix("--disable-extension=") {
            overrides.push(path_tau_config_settings::ExtensionCliOverride::Disable(
                extension.to_owned(),
            ));
        } else if arg == "--disable-extension"
            && let Some(extension) = args.next()
        {
            overrides.push(path_tau_config_settings::ExtensionCliOverride::Disable(
                extension.to_string_lossy().into_owned(),
            ));
        }
    }
    overrides
}

fn parse_harness_config_cli_overrides<I, S>(
    args: I,
) -> Result<Vec<tau_config::settings::HarnessConfigCliOverride>, String>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut overrides = Vec::new();
    let mut args = args.into_iter().map(Into::into);
    let _program = args.next();
    for arg in args {
        let arg = arg.to_string_lossy();
        if arg == "--" {
            break;
        }
        if let Some(value) = arg.strip_prefix("--harness-config=") {
            overrides.push(value.parse()?);
        }
    }
    Ok(overrides)
}

/// Describes how a bundled component gets its global tracing subscriber.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComponentLogging {
    /// `tau-cli` installs a stderr subscriber before invoking the component.
    CliStderr,
    /// The component installs its own subscriber, or does not emit tracing
    /// logs.
    RunnerManaged,
}

/// Target semantics selected by the public session-startup command.
#[derive(Clone, Debug, Eq, PartialEq)]
enum StartupMode {
    /// Mint and own a fresh session.
    New,
    /// Attach to an existing live session, selecting interactively when absent.
    Attach(Option<tau_proto::SessionId>),
    /// Resume persisted state, selecting interactively when absent.
    Resume(Option<tau_proto::SessionId>),
}

/// A startup request or one of the non-startup CLI commands.
enum DispatchCommand {
    Startup {
        args: cli::RunArgs,
        mode: StartupMode,
    },
    Other(cli::Command),
}

/// Whether dispatch must accept a fresh effective harness settings snapshot.
///
/// Commands that only inspect local state or connect to an existing daemon must
/// remain usable when configuration changes after that daemon's accepted
/// startup.
fn consumes_harness_settings(command: &DispatchCommand) -> bool {
    match command {
        DispatchCommand::Startup {
            mode: StartupMode::Attach(_),
            ..
        } => false,
        DispatchCommand::Startup { .. } => true,
        DispatchCommand::Other(cli::Command::Dev {
            command:
                cli::DevCommand::DumpInitialPrompt { .. }
                | cli::DevCommand::PrintPrompt { .. }
                | cli::DevCommand::PrintSystemPrompt
                | cli::DevCommand::PrintSkills { .. }
                | cli::DevCommand::PrintAgentsMd { .. }
                | cli::DevCommand::PrintTools
                | cli::DevCommand::PreviewDeclarations,
        }) => true,
        DispatchCommand::Other(cli::Command::Component { name, .. }) => name == "harness",
        DispatchCommand::Other(cli::Command::Serve { .. }) => true,
        _ => false,
    }
}

/// Returns whether a dispatch path rejects explicit alias flags even if an
/// internal validation path inspects harness settings. Of these paths, only
/// `dev tmux start` also rejects inherited alias variables.
fn rejects_model_reference_alias_inputs(command: &DispatchCommand) -> bool {
    !consumes_harness_settings(command)
        || matches!(
            command,
            DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::DumpInitialPrompt { .. }
            })
        )
}

/// Identify explicit options. The ordered argv scanner also sees trailing
/// payloads (e.g. `dev send` text), which Clap keeps out of these fields.
fn extension_flag(extensions: &cli::ExtensionOverrideArgs) -> Option<&'static str> {
    if !extensions.enable_extension.is_empty() {
        Some("--enable-extension")
    } else if !extensions.disable_extension.is_empty() {
        Some("--disable-extension")
    } else if extensions.enable_extensions_all != 0 {
        Some("--enable-extensions-all")
    } else if extensions.disable_extensions_all != 0 {
        Some("--disable-extensions-all")
    } else {
        None
    }
}

/// Reject launch flags that the selected command cannot apply. Version
/// printing returns before dispatch and therefore has no command.
fn check_launch_flags(
    command: Option<&DispatchCommand>,
    explicit_profile: bool,
    extensions: &cli::ExtensionOverrideArgs,
) -> Result<(), CliError> {
    let extension = extension_flag(extensions);
    let unsupported = |target: &str, flag: &str| {
        Err(CliError::Participant(format!(
            "{flag} cannot be used with {target}"
        )))
    };
    let target = match command {
        None => "--version",
        // These commands provide their own diagnostics.
        Some(
            DispatchCommand::Startup {
                mode: StartupMode::Attach(_),
                ..
            }
            | DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::Tmux { .. },
            }),
        ) => return Ok(()),
        Some(DispatchCommand::Other(cli::Command::Component {
            name,
            initial_ui_stdio,
            ..
        })) => {
            if explicit_profile {
                return Err(CliError::Participant(
                    "`tau component` cannot apply --profile in-process; set TAU_PROFILE before starting the component"
                        .to_owned(),
                ));
            }
            if name != "harness" {
                "`tau component`"
            } else if *initial_ui_stdio {
                "`tau component harness --initial-ui-stdio`"
            } else {
                return Ok(());
            }
        }
        Some(DispatchCommand::Other(cli::Command::Blob { .. })) => {
            return extension.map_or(Ok(()), |flag| unsupported("`tau blob download`", flag));
        }
        Some(DispatchCommand::Other(cli::Command::Provider { .. })) => "`tau provider`",
        Some(DispatchCommand::Other(cli::Command::Dev {
            command: cli::DevCommand::DumpInitialPrompt { .. },
        })) => "`tau dev dump-initial-prompt`",
        Some(command) if consumes_harness_settings(command) => return Ok(()),
        Some(_) => "this command",
    };
    explicit_profile
        .then_some("--profile")
        .or(extension)
        .map_or(Ok(()), |flag| unsupported(target, flag))
}

pub struct Component {
    /// Name accepted by the `tau component <name>` dispatcher.
    pub name: &'static str,
    /// Function that runs the component over stdin/stdout.
    pub runner: ComponentRunner,
    /// Owner of the component's tracing initialization.
    pub logging: ComponentLogging,
}

/// Parses CLI arguments via clap and dispatches to the appropriate
/// command.
///
/// # Safety
/// Invoke only at single-threaded process entry, before installing callbacks
/// or starting workers. Harness commands mutate the process environment.
#[allow(unsafe_code)]
pub unsafe fn main_with_args() -> ExitCode {
    // SAFETY: same process entry contract.
    unsafe { main_with_args_and_components(&[]) }
}

/// Parses CLI arguments via clap and dispatches to the appropriate
/// command, using caller-provided component registrations for
/// `component` dispatch.
///
/// # Safety
/// Invoke only at single-threaded process entry, before installing callbacks
/// or starting workers. Harness commands mutate the process environment.
#[allow(unsafe_code)]
pub unsafe fn main_with_args_and_components(components: &[Component]) -> ExitCode {
    if std::env::args_os()
        .skip(1)
        .eq([OsString::from("__tau-sharing-worker")])
    {
        return match tau_harness::run_sharing_worker() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    let build_revision = build_revision();
    tau_client::initialize_diagnostic_build_revision(build_revision.clone());
    tau_ext_provider_builtin::initialize_cache_diagnostic_build(build_revision);

    use clap::{CommandFactory, FromArgMatches};
    use tau_config::paths::{Directory, HARNESS_CONFIG_FILE_ENV, environment_path};

    let mut exec = None;
    let mut run = || -> Result<(), CliError> {
        let role_cli_overrides = parse_role_cli_overrides(std::env::args_os());
        let extension_cli_overrides = parse_extension_cli_overrides(std::env::args_os());
        let clap_command = cli::Cli::command();
        let clap_matches = clap_command.get_matches();
        let mut profile_was_explicitly_selected = matches!(
            clap_matches.value_source("profile"),
            Some(clap::parser::ValueSource::CommandLine)
        );
        let cli::Cli {
            version,
            mut harness,
            mut run,
            command,
        } = cli::Cli::from_arg_matches(&clap_matches)
            .expect("arguments accepted by Cli::command must parse as Cli");
        // Capture immediately after synchronous argument parsing. In
        // particular, exec preparation, tracing, and component callbacks may
        // start threads.
        let harness_environment = (!version && (
            matches!(&command, Some(cli::Command::Serve { .. }))
            || matches!(&command, Some(cli::Command::Component { name, .. }) if name == "harness")
        )).then(|| {
            // SAFETY: process entry contract still holds up to this point.
            unsafe { tau_harness::HarnessEnvironment::capture() }
        });
        let command = match command {
            Some(cli::Command::Exec(mut args)) => {
                if let Some(role) = args.role.take() {
                    harness.role = Some(role);
                }
                if let Some(profile) = args.profile.take() {
                    harness.profile = Some(profile);
                    profile_was_explicitly_selected = true;
                }
                run.ephemeral |= args.ephemeral;
                args.ephemeral = run.ephemeral;
                let invocation = exec.insert(exec::ExecRun::new(args));
                if version || run.prompt_stdin {
                    return Err(CliError::Exec(exec::ExecError::Input(
                        "`tau exec` cannot be combined with --version or --prompt-stdin".to_owned(),
                    )));
                }
                invocation.prepare()?;
                invocation.configure_startup(&mut harness)?;
                None
            }
            other => other,
        };
        let mut harness_config_overrides = parse_harness_config_cli_overrides(std::env::args_os())
            .map_err(CliError::Participant)?;
        let isolated = exec.as_ref().is_some_and(exec::ExecRun::isolated);
        let ambient = move |key: &str| {
            if isolated {
                None
            } else {
                std::env::var_os(key)
            }
        };
        let alias_input_presence = ModelReferenceAliasInputPresence {
            provider_flag: !harness.provider_alias.is_empty(),
            model_flag: !harness.model_alias.is_empty(),
            ..Default::default()
        };
        if version {
            check_launch_flags(
                None,
                profile_was_explicitly_selected,
                &harness.extension_overrides,
            )?;
            if harness.harness_config_file.is_some() {
                return Err(CliError::Participant(
                    "--harness-config-file cannot be used with --version".to_owned(),
                ));
            }
            reject_model_reference_alias_inputs(alias_input_presence, "version")?;
            if !harness.extra_agents_dirs.is_empty() {
                return Err(CliError::Participant(
                    "--agents-dir requires starting a harness".to_owned(),
                ));
            }
            println!("{}", version_label());
            return Ok(());
        }
        reject_legacy_config_path(run.config.as_deref())?;
        if matches!(&command, Some(cli::Command::Serve { .. }))
            && (run.ephemeral || run.prompt_stdin)
        {
            return Err(CliError::Participant(
                "`tau serve` does not accept --ephemeral or --prompt-stdin".to_owned(),
            ));
        }
        let command = match command {
            Some(cli::Command::Run(args)) => DispatchCommand::Startup {
                args,
                mode: StartupMode::New,
            },
            Some(cli::Command::Attach { session }) => DispatchCommand::Startup {
                args: run,
                mode: StartupMode::Attach(session),
            },
            Some(cli::Command::Resume { session }) => DispatchCommand::Startup {
                args: run,
                mode: StartupMode::Resume(session),
            },
            Some(command) => DispatchCommand::Other(command),
            None => DispatchCommand::Startup {
                args: run,
                mode: StartupMode::New,
            },
        };
        check_launch_flags(
            Some(&command),
            profile_was_explicitly_selected,
            &harness.extension_overrides,
        )?;
        let direct_harness_component = matches!(
            &command,
            DispatchCommand::Other(cli::Command::Component { name, .. }) if name == "harness"
        );
        let attaching = matches!(
            &command,
            DispatchCommand::Startup {
                mode: StartupMode::Attach(_),
                ..
            }
        );
        let dump_initial_prompt = matches!(
            &command,
            DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::DumpInitialPrompt { .. }
            })
        );
        let preview_declarations = matches!(
            &command,
            DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::PreviewDeclarations,
            })
        );
        let dev_tmux_start = matches!(
            &command,
            DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::Tmux {
                    command: cli::DevTmuxCommand::Start(_),
                },
            })
        );
        let consumes_harness_settings = consumes_harness_settings(&command);
        // Provider maintenance loads settings to resolve instance names and
        // named secrets, without starting or validating a live harness.
        let provider_maintenance = matches!(
            &command,
            DispatchCommand::Other(cli::Command::Provider { .. })
        );
        let supports_file = (consumes_harness_settings && !dump_initial_prompt)
            || provider_maintenance
            || matches!(&command, DispatchCommand::Other(cli::Command::Blob { .. }));
        if !harness.extra_agents_dirs.is_empty()
            && (!consumes_harness_settings || dump_initial_prompt || preview_declarations)
        {
            return Err(CliError::Participant(
                "--agents-dir requires starting a harness".to_owned(),
            ));
        }
        if harness.harness_config_file.is_some() && !supports_file {
            return Err(CliError::Participant(
                "--harness-config-file cannot be used with this command".to_owned(),
            ));
        }
        if harness.harness_config_file.is_some() && profile_was_explicitly_selected {
            return Err(CliError::Participant(
                "--harness-config-file cannot be used with --profile".to_owned(),
            ));
        }
        let config_file = harness.harness_config_file.clone().or_else(|| {
            // Attach loads no harness YAML on entry, but its interactive
            // provider authentication can later consult this source explicitly.
            if (supports_file || attaching)
                && harness.harness_config_dir.is_none()
                && !profile_was_explicitly_selected
            {
                environment_path(HARNESS_CONFIG_FILE_ENV)
            } else {
                None
            }
        });
        tau_config::paths::initialize(
            |directory| match directory {
                Directory::Config => harness.harness_config_dir.clone(),
                Directory::State => harness.harness_state_dir.clone(),
                Directory::Cache => harness.harness_cache_dir.clone(),
                Directory::Runtime => harness.harness_runtime_dir.clone(),
            },
            config_file,
        )?;
        if let Some(exec) = exec.as_mut() {
            exec.capture_state_dir();
        }
        let harness_config_file = supports_file
            .then(tau_config::paths::harness_config_file)
            .flatten();
        // A direct harness component reads its own alias environment. The tmux
        // launcher checks inherited inputs before handing off to a scratch Tau.
        let rejects_alias_inputs =
            rejects_model_reference_alias_inputs(&command) || direct_harness_component;
        let alias_environment = |key| {
            if !rejects_alias_inputs || dev_tmux_start {
                ambient(key)
            } else {
                None
            }
        };
        let provider_alias_environment =
            alias_environment(tau_config::settings::TAU_PROVIDER_ALIASES_ENV);
        let model_alias_environment =
            alias_environment(tau_config::settings::TAU_MODEL_ALIASES_ENV);
        if rejects_alias_inputs {
            reject_model_reference_alias_inputs(
                ModelReferenceAliasInputPresence {
                    provider_environment: provider_alias_environment.is_some(),
                    model_environment: model_alias_environment.is_some(),
                    ..alias_input_presence
                },
                if direct_harness_component {
                    "component harness"
                } else if dump_initial_prompt {
                    "dev dump-initial-prompt"
                } else {
                    "this command"
                },
            )?;
        }
        let alias_config_overrides = tau_config::settings::model_reference_alias_config_overrides(
            tau_config::settings::ModelReferenceAliasSources {
                provider_environment: provider_alias_environment,
                model_environment: model_alias_environment,
                provider_cli: &harness.provider_alias,
                model_cli: &harness.model_alias,
            },
        )
        .map_err(|error| CliError::Participant(error.to_string()))?;
        harness_config_overrides.extend(alias_config_overrides);
        if let DispatchCommand::Startup {
            args,
            mode: StartupMode::Attach(_),
        } = &command
        {
            reject_harness_config_overrides(&harness_config_overrides, "attach")?;
            reject_attach_startup_overrides(
                args.prompt_stdin,
                profile_was_explicitly_selected,
                harness.role.as_deref(),
                &role_cli_overrides,
                &extension_cli_overrides,
            )?;
        }
        let reads_extension_environment =
            (consumes_harness_settings && !dump_initial_prompt) || dev_tmux_start;
        let environment_extension_names = if reads_extension_environment {
            tau_config::settings::parse_enable_extensions_env(ambient(
                tau_config::settings::TAU_ENABLE_EXTENSIONS_ENV,
            ))
            .map_err(|error| CliError::Participant(error.to_string()))?
        } else {
            Vec::new()
        };
        // Declaration inspection never applies the runtime state-access
        // override. Isolated exec still applies it in the child harness.
        if reads_extension_environment && !preview_declarations {
            tau_config::settings::parse_tau_state_access_env(std::env::var_os(
                tau_config::settings::TAU_EXTENSION_TAU_STATE_ACCESS_ENV,
            ))
            .map_err(|error| CliError::Participant(error.to_string()))?;
        }
        match &command {
            DispatchCommand::Startup { .. }
            | DispatchCommand::Other(cli::Command::Dev {
                command:
                    cli::DevCommand::PrintPrompt { .. }
                    | cli::DevCommand::PrintSystemPrompt
                    | cli::DevCommand::PrintSkills { .. }
                    | cli::DevCommand::PrintAgentsMd { .. }
                    | cli::DevCommand::PrintTools
                    | cli::DevCommand::PreviewDeclarations,
            }) => {}
            DispatchCommand::Other(cli::Command::Share { .. }) => {
                reject_harness_config_overrides(&harness_config_overrides, "share public-id")?;
            }
            DispatchCommand::Other(cli::Command::Blob { .. }) => {}
            DispatchCommand::Other(cli::Command::Message { .. }) => {
                reject_harness_config_overrides(&harness_config_overrides, "message")?;
            }
            DispatchCommand::Other(cli::Command::Session { command }) => {
                let command_name = match command {
                    cli::SessionCommand::Stage { .. } => "session stage",
                    cli::SessionCommand::List(_) => "session list",
                    cli::SessionCommand::Kill { .. } => "session kill",
                    cli::SessionCommand::Show { .. } => "session show",
                    cli::SessionCommand::Stats { .. } => "session stats",
                    cli::SessionCommand::Cache(_) => "session cache",
                };
                reject_harness_config_overrides(&harness_config_overrides, command_name)?;
            }
            DispatchCommand::Other(cli::Command::Agent { command }) => {
                let command_name = match command {
                    cli::AgentCommand::List(_) => "agent list",
                    cli::AgentCommand::Unload(_) => "agent unload",
                    cli::AgentCommand::Load(_) => "agent load",
                    cli::AgentCommand::Trace(_) => "agent trace",
                    cli::AgentCommand::Cache(_) => "agent cache",
                    cli::AgentCommand::Export(_) => "agent export",
                };
                reject_harness_config_overrides(&harness_config_overrides, command_name)?;
            }
            DispatchCommand::Other(cli::Command::Init { .. }) => {
                reject_harness_config_overrides(&harness_config_overrides, "init")?;
            }
            DispatchCommand::Other(cli::Command::Provider { .. }) => {
                reject_harness_config_overrides(&harness_config_overrides, "provider")?;
            }
            DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::Send { .. },
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "dev send")?;
            }
            DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::Papercut { .. },
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "dev papercut")?;
            }
            DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::Tmux { .. },
            }) => {
                let profile_was_selected = profile_was_explicitly_selected
                    || (dev_tmux_start && ambient(tau_config::settings::TAU_PROFILE_ENV).is_some());
                reject_dev_tmux_startup_overrides(
                    profile_was_selected.then_some("selected"),
                    harness.role.as_deref(),
                    &role_cli_overrides,
                    &extension_cli_overrides,
                    &harness_config_overrides,
                )?;
            }
            DispatchCommand::Other(cli::Command::Dev {
                command: cli::DevCommand::DumpInitialPrompt { .. },
            }) => {
                reject_harness_config_overrides(
                    &harness_config_overrides,
                    "dev dump-initial-prompt",
                )?;
            }
            DispatchCommand::Other(cli::Command::Component { .. }) => {
                reject_harness_config_overrides(&harness_config_overrides, "component")?;
            }
            DispatchCommand::Other(cli::Command::Serve { .. }) => {}
            DispatchCommand::Other(cli::Command::Run(_) | cli::Command::Exec(_))
            | DispatchCommand::Other(cli::Command::Attach { .. })
            | DispatchCommand::Other(cli::Command::Resume { .. }) => {
                unreachable!("startup variants normalize to DispatchCommand::Startup")
            }
        }

        if let DispatchCommand::Other(cli::Command::Dev {
            command: cli::DevCommand::Tmux { command },
        }) = command
        {
            return dev_tmux::run(command);
        }

        // Declaration inspection owns a config-only loader. Do not route it
        // through ordinary validators that also consult state-owned settings.
        if preview_declarations {
            return preview_declarations::run(
                harness.profile.as_deref(),
                harness_config_file.as_deref(),
                &role_cli_overrides,
                &extension_cli_overrides,
                &environment_extension_names,
                &harness_config_overrides,
            );
        }
        let selected_profile = if consumes_harness_settings && harness_config_file.is_none() {
            if let Some(exec) = exec.as_ref() {
                let profile = harness.profile.clone();
                exec.await_io(move || {
                    tau_config::settings::selected_profile_in_from_sources(
                        &path_tau_config_settings::TauDirs::default(),
                        profile.as_deref(),
                        ambient(tau_config::settings::TAU_PROFILE_ENV),
                    )
                    .map_err(|error| CliError::Participant(error.to_string()))
                })?
            } else if dump_initial_prompt {
                // The dump itself uses built-ins. Keep the CLI preflight, but
                // don't select an ambient launch profile for it.
                tau_config::settings::selected_profile_in_from_sources(
                    &path_tau_config_settings::TauDirs::default(),
                    None,
                    None,
                )
                .map_err(|error| CliError::Participant(error.to_string()))?
            } else {
                tau_config::settings::selected_profile(harness.profile.as_deref())
                    .map_err(|error| CliError::Participant(error.to_string()))?
            }
        } else {
            None
        };
        let config_source = harness_config_file.as_deref().map_or(
            HarnessConfigSource::Discovered(selected_profile.as_ref()),
            HarnessConfigSource::File,
        );
        let launch_overrides = crate::daemon::DaemonCliOverrides {
            workdir: None,
            config_source,
            role: &role_cli_overrides,
            extension: &extension_cli_overrides,
            extension_environment: None,
            harness_config: &harness_config_overrides,
            extra_agents_dirs: &harness.extra_agents_dirs,
            isolated,
            memory_only_agent_store: false,
        };
        if let Some(exec) = exec.as_mut() {
            let file = harness_config_file.clone();
            let profile = selected_profile.clone();
            let role_overrides = role_cli_overrides.clone();
            let extension_overrides = extension_cli_overrides.clone();
            let config_overrides = harness_config_overrides.clone();
            let session_id = exec.await_io(move || {
                let source = file.as_deref().map_or(
                    HarnessConfigSource::Discovered(profile.as_ref()),
                    HarnessConfigSource::File,
                );
                validate_startup_settings(
                    source,
                    &role_overrides,
                    &extension_overrides,
                    &config_overrides,
                    Some(&environment_extension_names),
                )?;
                mint_configured_session_id(
                    &path_tau_config_settings::TauDirs::default(),
                    &std::env::current_dir()?,
                    source,
                    &role_overrides,
                    &config_overrides,
                )
            })?;
            let DispatchCommand::Startup { args, .. } = command else {
                unreachable!("exec normalizes to new session startup")
            };
            return exec.run(
                session_id,
                harness.role.as_deref(),
                launch_overrides,
                args.ephemeral,
            );
        }
        // For both discovered and explicit files, the spawned harness must
        // decode the parent's role, extension and config overrides from its
        // private environment before validating the effective settings.
        let validates_harness_settings = consumes_harness_settings
            && !matches!(
                &command,
                DispatchCommand::Other(cli::Command::Component {
                    name,
                    initial_ui_stdio: true,
                    ..
                }) if name == "harness"
            );
        if validates_harness_settings {
            validate_startup_settings(
                config_source,
                &role_cli_overrides,
                &extension_cli_overrides,
                &harness_config_overrides,
                reads_extension_environment.then_some(environment_extension_names.as_slice()),
            )?;
        }
        match command {
            DispatchCommand::Startup {
                args:
                    cli::RunArgs {
                        config,
                        prompt_stdin,
                        ephemeral,
                    },
                mode: startup_mode,
            } => {
                reject_legacy_config_path(config.as_deref())?;
                reject_ephemeral_incompatible(ephemeral, &startup_mode)?;
                let (session_id, session_status) = match &startup_mode {
                    StartupMode::Attach(session) => (
                        crate::daemon::resolve_attach_session_id(session.as_ref())?,
                        SessionLaunchStatus::Resumed,
                    ),
                    StartupMode::Resume(session) => (
                        resolve_resume_session_id(session.as_ref())?,
                        SessionLaunchStatus::Resumed,
                    ),
                    StartupMode::New => (
                        mint_configured_session_id(
                            &path_tau_config_settings::TauDirs::default(),
                            &std::env::current_dir()?,
                            config_source,
                            &role_cli_overrides,
                            &harness_config_overrides,
                        )?,
                        SessionLaunchStatus::New,
                    ),
                };
                let attach = matches!(startup_mode, StartupMode::Attach(_));
                if prompt_stdin {
                    prompt_stdin::run_prompt_stdin(
                        &session_id,
                        attach,
                        session_status,
                        harness.role.as_deref(),
                        launch_overrides,
                        ephemeral,
                    )
                } else {
                    run_chat(
                        &session_id,
                        attach,
                        session_status,
                        harness.role.as_deref(),
                        launch_overrides,
                        ephemeral,
                    )
                }
            }

            DispatchCommand::Other(cli::Command::Share {
                command: cli::ShareCommand::PublicId { identity_file },
            }) => {
                println!(
                    "{}",
                    tau_harness::sharing_public_id(&identity_file)
                        .map_err(|error| CliError::Participant(error.to_string()))?
                );
                Ok(())
            }
            DispatchCommand::Other(cli::Command::Blob {
                command: cli::BlobCommand::Download { uri },
            }) => blob_download::run(uri, harness.profile.as_deref(), &harness_config_overrides),
            DispatchCommand::Other(cli::Command::Message {
                recipient,
                message,
                wait_response,
                timeout,
                require_response_schema,
            }) => crate::message::run(
                recipient,
                message,
                wait_response.then_some(timeout),
                require_response_schema,
            ),
            DispatchCommand::Other(cli::Command::Session {
                command:
                    cli::SessionCommand::Stage {
                        session,
                        source,
                        destination,
                        extra_blob,
                    },
            }) => {
                let report = tau_harness::stage_session(
                    &source,
                    &session,
                    destination.as_deref(),
                    &extra_blob,
                )
                .map_err(|error| CliError::Io(io::Error::other(error.to_string())))?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(io::Error::other)?
                );
                Ok(())
            }
            DispatchCommand::Other(cli::Command::Session {
                command: cli::SessionCommand::Kill { session_ids },
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "session kill")?;
                kill_session::run(&session_ids)
            }

            DispatchCommand::Other(cli::Command::Session {
                command: cli::SessionCommand::List(args),
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "session list")?;
                list_sessions::run(&args)
            }

            DispatchCommand::Other(cli::Command::Session {
                command:
                    cli::SessionCommand::Show {
                        session_id,
                        sessions_dir,
                    },
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "session show")?;
                let sessions_dir =
                    sessions_dir.unwrap_or_else(tau_session_inspect::default_sessions_dir);
                for line in tau_session_inspect::session_lines(sessions_dir, &session_id)? {
                    println!("{line}");
                }
                Ok(())
            }

            DispatchCommand::Other(cli::Command::Session {
                command:
                    cli::SessionCommand::Stats {
                        session,
                        sessions_dir,
                    },
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "session stats")?;
                let sessions_dir =
                    sessions_dir.unwrap_or_else(tau_session_inspect::default_sessions_dir);
                let stats = tau_session_inspect::read_session_stats(&sessions_dir, &session)?
                    .ok_or_else(|| {
                        CliError::Participant(format!("session `{session}` not found"))
                    })?;
                let output = serde_toon::to_string(&stats).map_err(|error| {
                    CliError::Participant(format!("failed to serialize session stats: {error}"))
                })?;
                println!("{output}");
                Ok(())
            }

            DispatchCommand::Other(cli::Command::Agent {
                command: cli::AgentCommand::List(args),
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "agent list")?;
                list_agents::run(&args)
            }
            DispatchCommand::Other(cli::Command::Agent {
                command: cli::AgentCommand::Unload(args),
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "agent unload")?;
                agent_membership::run(&args, agent_membership::Action::Unload)
            }
            DispatchCommand::Other(cli::Command::Agent {
                command: cli::AgentCommand::Load(args),
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "agent load")?;
                agent_membership::run(&args, agent_membership::Action::Load)
            }
            DispatchCommand::Other(cli::Command::Agent {
                command: cli::AgentCommand::Cache(args),
            }) => run_cache_report(
                args.options,
                tau_session_inspect::CacheScope::Agent {
                    agent_id: args.agent_id,
                    include_descendants: args.include_descendants,
                },
            ),
            DispatchCommand::Other(cli::Command::Agent {
                command:
                    cli::AgentCommand::Export(cli::AgentExportArgs {
                        command: cli::AgentExportCommand::Chat(args),
                    }),
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "agent export chat")?;
                let use_toon = args.use_toon(std::env::var_os("AI_AGENT").as_deref());
                let agents_dir = args
                    .agents_dir
                    .unwrap_or_else(tau_session_inspect::default_agents_dir);
                let chat = tau_session_inspect::load_agent_chat(&agents_dir, &args.agent_id)?;
                let output = if use_toon {
                    chat.to_toon()?
                } else {
                    chat.to_markdown()
                };
                line_output::stream_stdout(|writer| writer.write_all(output.as_bytes()))
            }
            DispatchCommand::Other(cli::Command::Session {
                command: cli::SessionCommand::Cache(args),
            }) => run_cache_report(
                args.options,
                tau_session_inspect::CacheScope::Session(args.session_id),
            ),
            DispatchCommand::Other(cli::Command::Agent {
                command: cli::AgentCommand::Trace(args),
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "agent trace")?;
                let mode = match args.mode {
                    cli::AgentTraceMode::Lite => tau_session_inspect::AgentTraceMode::Lite,
                    cli::AgentTraceMode::Full => tau_session_inspect::AgentTraceMode::Full,
                };
                let format = match args.format {
                    cli::AgentTraceFormat::TauJsonl => {
                        tau_session_inspect::AgentTraceFormat::TauJsonl
                    }
                    cli::AgentTraceFormat::OtlpJson => {
                        tau_session_inspect::AgentTraceFormat::OtlpJson
                    }
                    cli::AgentTraceFormat::AgentToolsJsonl => {
                        tau_session_inspect::AgentTraceFormat::AgentToolsJsonl(mode)
                    }
                    cli::AgentTraceFormat::AgentToolsToon => {
                        tau_session_inspect::AgentTraceFormat::AgentToolsToon(mode)
                    }
                    cli::AgentTraceFormat::AgentPerformanceJsonl => {
                        tau_session_inspect::AgentTraceFormat::AgentPerformanceJsonl
                    }
                    cli::AgentTraceFormat::AgentContextJsonl => {
                        tau_session_inspect::AgentTraceFormat::AgentContextJsonl
                    }
                };
                validate_agent_trace_mode(args.format, args.mode)?;
                let mut output = tau_session_inspect::prepare_agent_trace(
                    &args
                        .agents_dir
                        .unwrap_or_else(tau_session_inspect::default_agents_dir),
                    &args.agent_id,
                    if args.include_descendants {
                        tau_session_inspect::DescendantSelection::Include
                    } else {
                        tau_session_inspect::DescendantSelection::RootOnly
                    },
                    format,
                )?;
                line_output::stream_stdout(|writer| output.copy_to(writer).map(|_| ()))
            }

            DispatchCommand::Other(cli::Command::Init { force }) => {
                reject_harness_config_overrides(&harness_config_overrides, "init")?;
                run_init(force)
            }

            DispatchCommand::Other(cli::Command::Provider { args }) => {
                reject_harness_config_overrides(&harness_config_overrides, "provider")?;
                tau_ext_provider_builtin::run_provider_cli(&args)
                    .map_err(|e| CliError::Participant(e.to_string()))
            }

            DispatchCommand::Other(cli::Command::Dev { command }) => match command {
                cli::DevCommand::Send {
                    session_id,
                    role,
                    line,
                } => {
                    reject_harness_config_overrides(&harness_config_overrides, "dev send")?;
                    send::run_send(
                        &session_id,
                        &line.join(" "),
                        role.as_deref().or(harness.role.as_deref()),
                    )
                }
                cli::DevCommand::DumpInitialPrompt { out, message } => {
                    reject_harness_config_overrides(
                        &harness_config_overrides,
                        "dev dump-initial-prompt",
                    )?;
                    tau_harness::dump_initial_prompt(&out, &message)?;
                    println!("wrote {}", out.display());
                    Ok(())
                }
                cli::DevCommand::PrintPrompt { enable_agents_md } => {
                    print_prompt::run_print_prompt(
                        harness.role.as_deref(),
                        enable_agents_md,
                        crate::daemon::DaemonCliOverrides {
                            extension_environment: Some(&environment_extension_names),
                            ..launch_overrides
                        },
                    )
                }
                cli::DevCommand::PrintSystemPrompt => {
                    let role =
                        required_harness_role(harness.role.as_deref(), "print-system-prompt")?;
                    print_prompt::run_print_system_prompt(
                        role,
                        crate::daemon::DaemonCliOverrides {
                            extension_environment: Some(&environment_extension_names),
                            ..launch_overrides
                        },
                    )
                }
                cli::DevCommand::PrintSkills { format, workdir } => {
                    print_skills::run_print_discovery(
                        print_skills::DiscoveryPrintOptions {
                            role: harness.role.as_deref(),
                            format,
                            agents_md: false,
                        },
                        crate::daemon::DaemonCliOverrides {
                            workdir: workdir.as_deref(),
                            extension_environment: Some(&environment_extension_names),
                            ..launch_overrides
                        },
                    )
                }
                cli::DevCommand::PrintAgentsMd { workdir } => print_skills::run_print_discovery(
                    print_skills::DiscoveryPrintOptions {
                        role: harness.role.as_deref(),
                        format: cli::SkillOutputFormat::Envelope,
                        agents_md: true,
                    },
                    crate::daemon::DaemonCliOverrides {
                        workdir: workdir.as_deref(),
                        extension_environment: Some(&environment_extension_names),
                        ..launch_overrides
                    },
                ),
                cli::DevCommand::PrintTools => print_tools::run_print_tools(
                    harness.role.as_deref(),
                    crate::daemon::DaemonCliOverrides {
                        extension_environment: Some(&environment_extension_names),
                        ..launch_overrides
                    },
                ),
                cli::DevCommand::Papercut { command } => papercut::run(command),
                cli::DevCommand::PreviewDeclarations => {
                    unreachable!("declaration inspection returns before runtime validation")
                }
                cli::DevCommand::Tmux { command } => {
                    let _ = command;
                    unreachable!("dev tmux dispatch returns before harness config validation")
                }
            },

            DispatchCommand::Other(cli::Command::Component {
                name,
                initial_ui_stdio,
                extra_agents_dirs,
            }) => {
                reject_harness_config_overrides(&harness_config_overrides, "component")?;
                if initial_ui_stdio && name != "harness" {
                    return Err(CliError::Participant(
                        "--initial-ui-stdio is only valid for `tau component harness`".to_owned(),
                    ));
                }
                if !extra_agents_dirs.is_empty() && name != "harness" {
                    return Err(CliError::Participant(
                        "--agents-dir is only valid for `tau component harness`".to_owned(),
                    ));
                }
                let mut roots = harness.extra_agents_dirs;
                roots.extend(extra_agents_dirs);
                if name == "harness" && initial_ui_stdio {
                    ui_logging::init_stderr_from_env("tau_harness=info,tau_cli=info,warn");
                    return tau_harness::run_component_with_internal_tools_and_initial_ui_stdio(
                        harness_environment.expect("harness component"),
                        tau_harness_tools::builtin_handlers(),
                        harness_config_file.as_deref(),
                        roots,
                    )
                    .map_err(|e| CliError::Participant(e.to_string()));
                }
                if name == "harness" {
                    ui_logging::init_stderr_from_env("tau_harness=info,tau_cli=info,warn");
                    return tau_harness::run_component_with_cli_options(
                        harness_environment.expect("harness component"),
                        tau_harness_tools::builtin_handlers(),
                        extension_cli_overrides.clone(),
                        harness_config_file.as_deref(),
                        roots,
                    )
                    .map_err(|error| CliError::Participant(error.to_string()));
                }
                let component = components
                    .iter()
                    .find(|component| component.name == name)
                    .ok_or_else(|| {
                        let available = std::iter::once("harness")
                            .chain(components.iter().map(|component| component.name))
                            .collect::<Vec<_>>()
                            .join(", ");
                        CliError::Participant(format!(
                            "unknown component: {name}\navailable: {available}"
                        ))
                    })?;
                match component.logging {
                    ComponentLogging::CliStderr => {
                        ui_logging::init_stderr_from_env("tau_harness=info,tau_cli=info,warn")
                    }
                    ComponentLogging::RunnerManaged => {}
                }
                (component.runner)().map_err(|e| CliError::Participant(e.to_string()))
            }
            DispatchCommand::Other(cli::Command::Serve {
                session,
                extra_agents_dirs,
                ready_json,
                create,
                existing,
                create_or_existing: _,
                reset_incompatible_session,
                bootstrap_prompt_file,
                bootstrap_id,
                mirror_extension_stderr,
            }) => {
                ui_logging::init_stderr_from_env("tau_harness=info,tau_cli=info,warn");
                let session = match session {
                    Some(session) => session,
                    None => mint_configured_session_id(
                        &path_tau_config_settings::TauDirs::default(),
                        &std::env::current_dir()?,
                        config_source,
                        &role_cli_overrides,
                        &harness_config_overrides,
                    )?,
                };
                let options = tau_harness::FixedSessionServeOptions {
                    environment: harness_environment.expect("serve"),
                    extra_agents_dirs: harness
                        .extra_agents_dirs
                        .into_iter()
                        .chain(extra_agents_dirs)
                        .collect(),
                    session_id: &session,
                    ready_json,
                    reset_incompatible_session,
                    config_source,
                    startup_role: harness.role.as_deref(),
                    environment_extension_names: &environment_extension_names,
                    extension_cli_overrides: &extension_cli_overrides,
                    role_cli_overrides: &role_cli_overrides,
                    harness_config_overrides: &harness_config_overrides,
                    internal_tool_handlers: tau_harness_tools::builtin_handlers(),
                    bootstrap: bootstrap_prompt_file
                        .as_deref()
                        .zip(bootstrap_id.as_ref())
                        .map(|(prompt_file, id)| tau_harness::BootstrapPromptOptions {
                            prompt_file,
                            id,
                        }),
                    mirror_extension_stderr,
                };
                if create {
                    tau_harness::run_create_session_component_with_internal_tools(options)
                } else if existing {
                    tau_harness::run_existing_session_component_with_internal_tools(options)
                } else {
                    tau_harness::run_create_or_existing_session_component_with_internal_tools(
                        options,
                    )
                }
                .map_err(|error| CliError::Participant(error.to_string()))
            }
            DispatchCommand::Other(
                cli::Command::Run(_)
                | cli::Command::Exec(_)
                | cli::Command::Attach { .. }
                | cli::Command::Resume { .. },
            ) => {
                unreachable!("startup variants normalize to DispatchCommand::Startup")
            }
        }
    };

    let result = run();
    let result = match exec {
        Some(exec) => exec.finish(result),
        None => result,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => error.report_exit(std::io::stderr().lock()),
    }
}

/// Runs the dependency-light cache inspector without connecting to a daemon.
fn run_cache_report(
    args: cli::CacheArgs,
    scope: tau_session_inspect::CacheScope,
) -> Result<(), CliError> {
    let options = tau_session_inspect::CacheOptions {
        state_dir: args
            .state_dir
            .unwrap_or_else(tau_session_inspect::default_state_dir),
        scope,
        prompt: args.prompt,
        selection: tau_session_inspect::CacheSelection {
            since_unix_micros: args.since,
            until_unix_micros: args.until,
            model: args.model,
            operation: args.operation.map(|operation| match operation {
                cli::CacheOperation::Inference => tau_session_inspect::CacheOperation::Inference,
                cli::CacheOperation::StandaloneCompaction => {
                    tau_session_inspect::CacheOperation::StandaloneCompaction
                }
                cli::CacheOperation::CacheRefresh => {
                    tau_session_inspect::CacheOperation::CacheRefresh
                }
            }),
            attempt: args.attempt,
            require_exact_chain: args.require_exact_chain,
            group_by: args
                .group_by
                .into_iter()
                .map(|group| match group {
                    cli::CacheGroup::Model => tau_session_inspect::CacheGroup::Model,
                    cli::CacheGroup::Backend => tau_session_inspect::CacheGroup::Backend,
                    cli::CacheGroup::Controls => tau_session_inspect::CacheGroup::Controls,
                })
                .collect(),
        },
        view: match args.view {
            cli::CacheView::Summary => tau_session_inspect::CacheView::Summary,
            cli::CacheView::Attribution => tau_session_inspect::CacheView::Attribution,
            cli::CacheView::Continuity => tau_session_inspect::CacheView::Continuity,
            cli::CacheView::Geometry => tau_session_inspect::CacheView::Geometry,
            cli::CacheView::Gaps => tau_session_inspect::CacheView::Gaps,
        },
        limits: tau_session_inspect::CacheScanLimits {
            compressed_file_bytes: args.max_compressed_bytes,
            decompressed_file_bytes: args.max_decompressed_bytes,
            total_decompressed_bytes: args.max_total_bytes,
            working_memory_bytes: args.max_memory_bytes,
        },
        producer_build: build_revision(),
        index: args.index,
    };
    let report =
        tau_session_inspect::read_cache_report(&options).map_err(|_| CliError::CacheInvalid)?;
    line_output::stream_stdout(|writer| match (args.format, args.view) {
        (cli::CacheFormat::Summary, cli::CacheView::Summary) => report.write_summary(writer),
        (cli::CacheFormat::Summary, _) | (cli::CacheFormat::Jsonl, _) => report.write_jsonl(writer),
    })?;
    if report.index_written() {
        eprintln!(
            "Wrote a private disposable cache index; it contains linkable evidence and must be deleted manually when no longer needed."
        );
    }
    if report.is_partial() {
        Err(CliError::CachePartial)
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
