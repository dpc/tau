//! User settings loaded from `~/.config/tau/` with `.d/` directory
//! overrides. Primary config files:
//!
//! - `cli.yaml` — CLI display preferences
//! - `harness.yaml` — harness settings, extensions, and roles
//!
//! Uses the `config` crate for layered YAML loading.

mod codemode;
mod compaction_idle;
mod extension_launch;
mod sharing;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::num::{NonZeroU8, NonZeroU16, NonZeroU64};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};
use std::{fmt, io as path_std_io};

pub use codemode::{
    Codemode, CodemodePolicy, CodemodeSelection, Interpreter, PROVIDER_CODEMODE_KEY,
};
pub use compaction_idle::CompactionIdle;
pub use extension_launch::ExtensionLaunchPolicy;
use indexmap::IndexMap;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
pub use sharing::Sharing;
use tau_proto::{
    ModelId, ModelName, ModelTag, PromptContent, PromptPriority, ProviderName, ToolName, ToolTag,
};

use crate::inter_session_policy::InterSessionPolicy;
use crate::paths::Directory;
use crate::web_tools::*;

// ---------------------------------------------------------------------------
// Built-in configuration resources
//
// Tau ships its baseline `cli.yaml`, `cli-bindings.yaml` and
// `harness.yaml` as ordinary source files under
// `crates/tau-config/config/`, embedded via `include_str!`. They are layered
// underneath user files, with a small role-merge pass for role metadata whose
// semantics differ from generic YAML array replacement.
// ---------------------------------------------------------------------------

const BUILT_IN_CLI_YAML: &str = include_str!("../config/built-in.cli.yaml");
const BUILT_IN_CLI_BINDINGS_YAML: &str = include_str!("../config/built-in.cli-bindings.yaml");

/// Built-in lower effective bound for activating-input `wait` tool calls.
pub const DEFAULT_WAIT_TIMEOUT_MINIMUM_MINUTES: u64 = 1;
/// Built-in upper effective bound for activating-input `wait` tool calls.
pub const DEFAULT_WAIT_TIMEOUT_MAXIMUM_MINUTES: u64 = 1_440;
const BUILT_IN_HARNESS_YAML: &str = include_str!("../config/built-in.harness.yaml");
/// Default model-visible instruction for a context-size alert.
const DEFAULT_CONTEXT_SIZE_ALERT_MESSAGE: &str =
    "Context usage has crossed the configured alert threshold.";

/// One positive retention duration written as an ASCII decimal plus one unit.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RetentionDuration(Duration);

impl RetentionDuration {
    /// Returns the validated standard-library duration.
    #[must_use]
    pub const fn duration(self) -> Duration {
        self.0
    }
}

impl FromStr for RetentionDuration {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some((&unit, digits)) = value.as_bytes().split_last() else {
            return Err(retention_duration_error());
        };
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return Err(retention_duration_error());
        }
        let multiplier = match unit {
            b's' => 1,
            b'm' => 60,
            b'h' => 60 * 60,
            b'd' => 24 * 60 * 60,
            b'w' => 7 * 24 * 60 * 60,
            _ => return Err(retention_duration_error()),
        };
        let amount = value[..value.len() - 1]
            .parse::<u64>()
            .map_err(|_| "retention duration decimal overflows u64".to_owned())?;
        let seconds = amount
            .checked_mul(multiplier)
            .filter(|seconds| *seconds != 0)
            .ok_or_else(|| {
                "retention duration must be positive and fit in u64 seconds".to_owned()
            })?;
        Ok(Self(Duration::from_secs(seconds)))
    }
}

impl Serialize for RetentionDuration {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&format!("{}s", self.0.as_secs()))
    }
}

impl<'de> Deserialize<'de> for RetentionDuration {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

fn retention_duration_error() -> String {
    "retention duration must be a positive ASCII decimal followed by exactly one of s, m, h, d, or w"
        .to_owned()
}

/// One positive whole-minute activating-input wait timeout.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WaitTimeoutMinutes(NonZeroU16);

impl WaitTimeoutMinutes {
    /// Creates a positive timeout representable by persisted wait metadata.
    #[must_use]
    pub const fn new(minutes: u16) -> Option<Self> {
        match NonZeroU16::new(minutes) {
            Some(minutes) => Some(Self(minutes)),
            None => None,
        }
    }

    /// Returns the timeout as whole minutes.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get() as u64
    }

    /// Returns the timeout as a scheduling duration.
    #[must_use]
    pub const fn duration(self) -> Duration {
        Duration::from_secs(self.get() * 60)
    }
}

/// Validated inclusive bounds for activating-input wait timeouts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaitTimeoutBounds {
    /// Smallest effective activating-input wait timeout.
    minimum: WaitTimeoutMinutes,
    /// Largest effective activating-input wait timeout.
    maximum: WaitTimeoutMinutes,
}

impl WaitTimeoutBounds {
    /// Creates ordered inclusive timeout bounds.
    #[must_use]
    pub const fn new(minimum: WaitTimeoutMinutes, maximum: WaitTimeoutMinutes) -> Option<Self> {
        if minimum.get() <= maximum.get() {
            Some(Self { minimum, maximum })
        } else {
            None
        }
    }

    /// Returns the configured minimum timeout.
    #[must_use]
    pub const fn minimum(self) -> WaitTimeoutMinutes {
        self.minimum
    }

    /// Returns the configured maximum timeout.
    #[must_use]
    pub const fn maximum(self) -> WaitTimeoutMinutes {
        self.maximum
    }

    /// Returns the configured minimum as a scheduling duration.
    #[must_use]
    pub const fn minimum_duration(self) -> Duration {
        self.minimum.duration()
    }

    /// Returns the configured maximum as a scheduling duration.
    #[must_use]
    pub const fn maximum_duration(self) -> Duration {
        self.maximum.duration()
    }

    /// Clamps a positive requested minute count to this effective policy.
    #[must_use]
    pub fn clamp(self, requested_minutes: u64) -> WaitTimeoutMinutes {
        let minutes = requested_minutes.clamp(self.minimum.get(), self.maximum.get());
        WaitTimeoutMinutes(NonZeroU16::new(minutes as u16).expect("validated wait bounds"))
    }

    /// Clamps a positive wide integer from decoded tool input to this policy.
    #[must_use]
    pub fn clamp_integer(self, requested_minutes: i128) -> WaitTimeoutMinutes {
        let minutes = requested_minutes.clamp(
            i128::from(self.minimum.0.get()),
            i128::from(self.maximum.0.get()),
        );
        WaitTimeoutMinutes(
            NonZeroU16::new(minutes as u16).expect("validated positive decoded wait timeout"),
        )
    }

    fn from_raw(minimum: u64, maximum: u64) -> Result<Self, String> {
        if minimum < 1 {
            return Err("wait_timeout_minimum_minutes must be at least 1".to_owned());
        }
        if maximum < 1 {
            return Err("wait_timeout_maximum_minutes must be at least 1".to_owned());
        }
        if u64::from(u16::MAX) < maximum {
            return Err(format!(
                "wait_timeout_maximum_minutes must not exceed {}",
                u16::MAX
            ));
        }
        if maximum < minimum {
            return Err(
                "wait_timeout_minimum_minutes must not exceed wait_timeout_maximum_minutes"
                    .to_owned(),
            );
        }
        let minimum = WaitTimeoutMinutes(
            NonZeroU16::new(minimum as u16).expect("validated positive bounded wait minimum"),
        );
        let maximum = WaitTimeoutMinutes(
            NonZeroU16::new(maximum as u16).expect("validated positive bounded wait maximum"),
        );
        Ok(Self { minimum, maximum })
    }

    /// Returns the built-in effective timeout policy.
    #[must_use]
    pub fn built_in() -> Self {
        Self::from_raw(
            DEFAULT_WAIT_TIMEOUT_MINIMUM_MINUTES,
            DEFAULT_WAIT_TIMEOUT_MAXIMUM_MINUTES,
        )
        .expect("built-in wait timeout bounds are valid")
    }
}

fn parse_built_in_yaml<T: for<'de> Deserialize<'de>>(name: &str, text: &str) -> T {
    serde_yaml_ng::from_str(text).unwrap_or_else(|err| {
        panic!("tau ships with malformed {name}: {err}\nthis is a bug; please report it")
    })
}

// ---------------------------------------------------------------------------
// Extension environment input
// ---------------------------------------------------------------------------

/// Supported environment variable for additively enabling configured
/// extensions.
pub const TAU_ENABLE_EXTENSIONS_ENV: &str = "TAU_ENABLE_EXTENSIONS";
/// Emergency process-wide override for supervised extension Tau-state access.
pub const TAU_EXTENSION_TAU_STATE_ACCESS_ENV: &str = "TAU_EXTENSION_TAU_STATE_ACCESS";

/// Who supplies the filesystem view for all supervised extensions on Linux.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionFilesystemIsolation {
    /// Require Tau's outer user and mount namespaces.
    #[default]
    Harness,
    /// Rely on deployment policy, without installing Tau's mounts.
    External,
}

/// Visibility of Tau's state root in a supervised extension mount namespace.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TauStateAccess {
    /// Present an empty Tau-state tree, restoring only approved owned paths.
    Hidden,
    /// Present Tau state read-only, restoring only approved owned writable
    /// paths.
    #[default]
    ReadOnly,
}

/// Visibility of Tau harness runtime sockets in a supervised extension mount
/// namespace.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TauRuntimeSocketAccess {
    /// Present an empty read-only harness runtime directory.
    #[default]
    Hidden,
    /// Present the ambient harness runtime directory for discovery and
    /// connection.
    Ambient,
}

impl std::fmt::Display for TauStateAccess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Hidden => "hidden",
            Self::ReadOnly => "read_only",
        })
    }
}

/// Failure while parsing [`TAU_EXTENSION_TAU_STATE_ACCESS_ENV`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TauStateAccessEnvError(
    /// Human-readable exact-token validation failure.
    String,
);

impl fmt::Display for TauStateAccessEnvError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TauStateAccessEnvError {}

/// Parses the exact emergency Tau-state access override token.
pub fn parse_tau_state_access_env(
    value: Option<OsString>,
) -> Result<Option<TauStateAccess>, TauStateAccessEnvError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.into_string().map_err(|_| {
        TauStateAccessEnvError(format!(
            "{TAU_EXTENSION_TAU_STATE_ACCESS_ENV} must be valid UTF-8 and exactly hidden or read_only"
        ))
    })?;
    match value.as_str() {
        "hidden" => Ok(Some(TauStateAccess::Hidden)),
        "read_only" => Ok(Some(TauStateAccess::ReadOnly)),
        _ => Err(TauStateAccessEnvError(format!(
            "{TAU_EXTENSION_TAU_STATE_ACCESS_ENV} must be exactly hidden or read_only"
        ))),
    }
}

/// Failure while parsing [`TAU_ENABLE_EXTENSIONS_ENV`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnableExtensionsEnvError(String);

impl fmt::Display for EnableExtensionsEnvError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for EnableExtensionsEnvError {}

/// Parses `TAU_ENABLE_EXTENSIONS` as a strict comma-separated list of exact
/// names.
///
/// ASCII space and tab around names are ignored. Empty values are a no-op and
/// duplicate names are retained only at their first occurrence.
///
/// # Errors
///
/// Returns a source-specific diagnostic for non-UTF-8 input, empty items, or
/// names outside Tau's exact extension-name grammar.
pub fn parse_enable_extensions_env(
    value: Option<OsString>,
) -> Result<Vec<String>, EnableExtensionsEnvError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let value = value.into_string().map_err(|_| {
        EnableExtensionsEnvError(format!(
            "{TAU_ENABLE_EXTENSIONS_ENV} must be valid UTF-8 and contain NAME[,NAME...]"
        ))
    })?;
    let value = value.trim_matches([' ', '\t']);
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for (index, item) in value.split(',').enumerate() {
        let name = item.trim_matches([' ', '\t']);
        if name.is_empty() {
            return Err(EnableExtensionsEnvError(format!(
                "{TAU_ENABLE_EXTENSIONS_ENV} item {} is empty; expected NAME[,NAME...]",
                index + 1
            )));
        }
        validate_extension_name(name).map_err(|_| {
            EnableExtensionsEnvError(format!(
                "{TAU_ENABLE_EXTENSIONS_ENV} item {} is invalid; names may contain only ASCII letters, digits, '_' and '-'",
                index + 1
            ))
        })?;
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

// ---------------------------------------------------------------------------
// CLI settings
// ---------------------------------------------------------------------------

/// Policy for interactive prompt editing.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EditingMode {
    /// Use Tau's nonmodal editing controls.
    #[default]
    Default,
    /// Use selection-first Helix editing with an edge cursor.
    HelixDpc,
}

impl EditingMode {
    /// Returns the name used in CLI settings and commands.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::HelixDpc => "helix-dpc",
        }
    }

    /// Parses an editing mode as entered in a `:set` command.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Self::Default),
            "helix-dpc" => Some(Self::HelixDpc),
            _ => None,
        }
    }
}

/// CLI display settings loaded from `cli.yaml`.
///
/// Has no `Default` impl on purpose — the baseline lives in
/// `config/built-in.cli.yaml` and is layered in by the loader. Use
/// [`CliSettings::built_in`] when you need a fresh, populated value
/// in a test or fallback.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliSettings {
    /// Show a greeting message on startup.
    pub greeting: bool,
    /// Show the tau ASCII logo on startup.
    pub show_logo: bool,
    /// Use a bar-shaped cursor in the CLI. When false, use a steady
    /// block cursor instead.
    pub bar_cursor: bool,
    /// Prompt editing style; helix-dpc always uses a bar cursor.
    pub editing_mode: EditingMode,
    /// Whether the CLI UI responds to mouse activity.
    ///
    /// This static `cli.yaml` setting defaults to true. When false, the CLI
    /// disables terminal mouse reporting while it owns the terminal, so the
    /// terminal handles wheel scrolling, selection, and links natively. It is
    /// not a runtime `:set` option because terminal feature ownership is
    /// acquired when the CLI starts.
    pub mouse: bool,
    /// Maximum original bytes exported to the clipboard, for raw and
    /// copied-file writes. Defaults to 16 MiB and cannot exceed the
    /// blob object ceiling.
    #[serde(deserialize_with = "deserialize_clipboard_export_max_bytes")]
    pub clipboard_export_max_bytes: tau_proto::BlobSize,
    /// Whether prompt-draft liveness events include the current prompt buffer.
    ///
    /// This static `cli.yaml` setting defaults to false. It is intentionally
    /// not a runtime `:set` option because prompt drafts can reach live
    /// subscribers and best-effort diagnostic logs.
    pub send_prompt_draft_content: bool,
    /// Configurable markers, kept at the top level of cli.yaml.
    #[serde(flatten)]
    pub symbols: CliSymbols,
    /// Whether to render file-mutation diffs in their full expanded
    /// form by default.
    pub show_diff: bool,
    /// Whether to render the agent's reasoning summary by default.
    pub show_thinking: bool,
    /// Whether to render per-turn token usage stats by default.
    pub show_turn_stats: bool,
    /// Whether to render the full-redraw debug counter in the model
    /// status bar by default.
    pub redraw_counter: bool,
    /// Maximum number of rendered history lines to replay to the terminal on a
    /// full redraw by default.
    pub redraw_history_size: usize,
    /// Whether Markdown links use clickable OSC 8 terminal hyperlinks.
    pub osc8_links: bool,
    /// Whether to render UI↔harness socket throughput in the model
    /// status bar by default.
    pub show_ui_io: bool,
    /// How top-level harness tool calls are rendered by default.
    pub show_tools: ShowTools,
    /// How calls from Python are rendered; `None` follows `show_tools`.
    pub show_codemode_tools: Option<ShowTools>,
    /// How inter-agent and user-agent messages are rendered in the transcript.
    pub show_messages: ShowMessages,
    /// Whether to render harness-internal prompt facts in the transcript.
    pub show_internal_prompts: bool,
    /// Default verbose-mode visibility threshold for diagnostic notices.
    pub notice_level: tau_proto::NoticeLevel,
    /// Deprecated compatibility setting for old routine status visibility.
    pub show_status: ShowStatus,
    /// Whether to show a compact indicator when the prompt input is locally
    /// scrolled.
    pub show_prompt_scroll_indicator: bool,
    /// Which terminal color theme selector to use.
    pub theme: CliTheme,
    /// Prompt-text completion rules keyed by word prefix. Values name
    /// the completer to run, optionally followed by completer arguments.
    /// Intrinsic first-non-whitespace colon command mode takes precedence.
    #[serde(default)]
    pub completions: HashMap<String, String>,
    /// Key bindings for prompt-local actions. Defaults to an
    /// empty map at the serde layer; the loader merges
    /// `built-in.cli-bindings.yaml` underneath the user's bindings.
    #[serde(default)]
    pub bind: HashMap<String, CliBindingAction>,
}

/// Leading symbols for live prompts and transcript entries.
#[derive(Clone, Debug, Deserialize)]
pub struct CliSymbols {
    /// Symbol shown before the input prompt and queued prompts.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub prompt_symbol: String,
    /// Symbol shown before submitted prompts in the transcript.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub submitted_prompt_symbol: String,
    /// Symbol shown before live prompt in Helix Normal mode.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub normal_prompt_symbol: String,
    /// Symbol shown before live prompt in Helix Select mode.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub select_prompt_symbol: String,
    /// Symbol shown before streaming agent responses.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub streaming_response_symbol: String,
    /// Symbol shown before completed agent responses.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub response_symbol: String,
    /// Symbol shown before visible thinking blocks.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub thinking_symbol: String,
    /// Symbol shown before agent and external messages.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub message_symbol: String,
    /// Symbol shown before structured status updates.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub status_update_symbol: String,
    /// Symbol shown before UI and harness notices.
    #[serde(deserialize_with = "deserialize_cli_symbol")]
    pub notice_symbol: String,
}

/// Flattening buffers scalars before decoding the marker fields. Restore
/// the same conversion that config applies to top-level String fields.
fn deserialize_cli_symbol<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    config::Value::deserialize(deserializer)?
        .into_string()
        .map_err(D::Error::custom)
}

/// Rejects fractional and coerced scalar values before applying the blob
/// object bound; the config deserializer otherwise truncates floats to u64.
fn deserialize_clipboard_export_max_bytes<'de, D>(
    deserializer: D,
) -> Result<tau_proto::BlobSize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let bytes = value.as_u64().ok_or_else(|| {
        D::Error::custom("clipboard_export_max_bytes must be an integer byte count")
    })?;
    tau_proto::BlobSize::new(bytes).map_err(|_| {
        D::Error::custom(format!(
            "clipboard_export_max_bytes must not exceed {} bytes",
            tau_proto::BLOB_MAX_BYTES
        ))
    })
}

impl CliSettings {
    /// The fully-populated baseline that ships with tau, parsed from
    /// the embedded `built-in.cli.yaml` plus `built-in.cli-bindings.yaml`.
    pub fn built_in() -> Self {
        let mut s: Self = parse_built_in_yaml("built-in.cli.yaml", BUILT_IN_CLI_YAML);
        s.bind = default_cli_bindings();
        s
    }

    /// Return the default runtime UI state derived from static CLI config.
    #[must_use]
    pub fn default_state(&self) -> CliState {
        CliState {
            show_diff: self.show_diff,
            show_thinking: self.show_thinking,
            show_turn_stats: self.show_turn_stats,
            redraw_counter: self.redraw_counter,
            redraw_history_size: self.redraw_history_size,
            show_ui_io: self.show_ui_io,
            show_tools: self.show_tools,
            show_codemode_tools: self.show_codemode_tools,
            show_messages: self.show_messages,
            show_internal_prompts: self.show_internal_prompts,
            notice_level: self.notice_level,
            show_status: self.show_status,
            show_prompt_scroll_indicator: self.show_prompt_scroll_indicator,
            configured_editing_mode: self.editing_mode,
            editing_mode_override: None,
        }
    }
}

/// CLI key binding action.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CliBindingAction {
    /// Action name, e.g. `submit-prompt`, `insert-newline`,
    /// `shell-prompt-insert`, `shell-prompt-edit`, `shell-prompt-edit-chat`,
    /// `fast-toggle`, `cycle-role`, `cycle-role-group`, `agent-previous`,
    /// or `agent-next`.
    pub action: String,
    /// Shell command to execute. `None` for actions that don't shell
    /// out (e.g. `submit-prompt`, `insert-newline`,
    /// `prompt-previous`, `prompt-next`, `fast-toggle`, `cycle-role`,
    /// `cycle-role-group`, `agent-previous`, or `agent-next`).
    pub command: Option<String>,
    /// Whether to trim command stdout before insertion.
    pub trim: bool,
}

impl Default for CliBindingAction {
    fn default() -> Self {
        Self {
            action: "shell-prompt-insert".to_owned(),
            command: None,
            trim: false,
        }
    }
}

/// Parse the embedded `built-in.cli-bindings.yaml`. Called from
/// [`CliSettings::built_in`] and from [`load_cli_settings_in`] (the
/// latter overlays user bindings on top of this baseline so users
/// don't lose unmentioned keys when they customize a single chord).
pub(crate) fn default_cli_bindings() -> HashMap<String, CliBindingAction> {
    parse_built_in_yaml("built-in.cli-bindings.yaml", BUILT_IN_CLI_BINDINGS_YAML)
}

// ---------------------------------------------------------------------------
// CLI runtime state
// ---------------------------------------------------------------------------

/// Mutable CLI state persisted across runs at
/// `<state_dir>/cli.json`. Distinct from `CliSettings` (config) —
/// this file is written by the CLI itself in response to
/// `:set <name> <value>` commands.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct CliState {
    /// Whether to render file-mutation diffs in their full expanded
    /// form (vs the compact `+N/-M` chip). Controlled by
    /// `:set show-diff <true|false>`.
    pub show_diff: bool,
    /// Whether to render the agent's reasoning summary (the
    /// `agent.thinking` block). Controlled by
    /// `:set show-thinking <true|false>`.
    pub show_thinking: bool,
    /// Whether to render per-turn token usage stats below agent
    /// responses. Controlled by `:set show-turn-stats <true|false>`.
    pub show_turn_stats: bool,
    /// Whether to render the full-redraw debug counter in the model
    /// status bar. Controlled by `:set redraw-counter <true|false>`.
    pub redraw_counter: bool,
    /// Maximum number of rendered history lines replayed to the terminal on a
    /// full redraw. Controlled by `:set redraw-history-size <lines>`.
    pub redraw_history_size: usize,
    /// Whether to render UI↔harness socket throughput in the model
    /// status bar. Controlled by `:set show-ui-io <true|false>`.
    pub show_ui_io: bool,
    /// How top-level harness tool calls are rendered. Controlled by
    /// `:set show-tools <off|summarize-turn|summarize-prompt|compact|full>`.
    pub show_tools: ShowTools,
    /// How calls from Python are rendered; `None` follows `show_tools`.
    pub show_codemode_tools: Option<ShowTools>,
    /// How messages between agents are rendered in the transcript. Controlled
    /// by `:set show-messages <mode>`.
    pub show_messages: ShowMessages,
    /// Whether to render typed harness-internal prompt facts. Controlled by
    /// `:set show-internal-prompts <on|off>`.
    pub show_internal_prompts: bool,
    /// Verbose-mode diagnostic visibility threshold, controlled by
    /// `:set notice-level <critical|warning|info|debug|trace>`.
    pub notice_level: tau_proto::NoticeLevel,
    /// Deprecated compatibility setting for old routine status visibility.
    pub show_status: ShowStatus,
    /// Whether to show a compact indicator when the prompt input has hidden
    /// rows. Controlled by `:set show-prompt-scroll-indicator <true|false>`.
    pub show_prompt_scroll_indicator: bool,
    /// Mode inherited from layered CLI configuration, never saved to state.
    #[serde(skip)]
    pub configured_editing_mode: EditingMode,
    /// Mode explicitly selected with `:set editing-mode`.
    #[serde(rename = "editing_mode", skip_serializing_if = "Option::is_none")]
    pub editing_mode_override: Option<EditingMode>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct CliStatePatch {
    show_diff: Option<bool>,
    show_thinking: Option<bool>,
    show_turn_stats: Option<bool>,
    redraw_counter: Option<bool>,
    redraw_history_size: Option<usize>,
    show_ui_io: Option<bool>,
    show_tools: Option<ShowTools>,
    #[serde(default, deserialize_with = "present_option")]
    show_codemode_tools: Option<Option<ShowTools>>,
    show_messages: Option<ShowMessages>,
    /// Optional persisted diagnostic visibility override for harness prompts.
    show_internal_prompts: Option<bool>,
    notice_level: Option<tau_proto::NoticeLevel>,
    show_status: Option<ShowStatus>,
    show_prompt_scroll_indicator: Option<bool>,
    editing_mode: Option<EditingMode>,
}

impl CliStatePatch {
    fn apply_to(self, mut state: CliState) -> CliState {
        if let Some(value) = self.show_diff {
            state.show_diff = value;
        }
        if let Some(value) = self.show_thinking {
            state.show_thinking = value;
        }
        if let Some(value) = self.show_turn_stats {
            state.show_turn_stats = value;
        }
        if let Some(value) = self.redraw_counter {
            state.redraw_counter = value;
        }
        if let Some(value) = self.redraw_history_size {
            state.redraw_history_size = value;
        }
        if let Some(value) = self.show_ui_io {
            state.show_ui_io = value;
        }
        if let Some(value) = self.show_tools {
            state.show_tools = value;
        }
        if let Some(value) = self.show_codemode_tools {
            state.show_codemode_tools = value;
        }
        if let Some(value) = self.show_messages {
            state.show_messages = value;
        }
        if let Some(value) = self.show_internal_prompts {
            state.show_internal_prompts = value;
        }
        if let Some(value) = self.notice_level {
            state.notice_level = value;
        }
        if let Some(value) = self.show_status {
            state.show_status = value;
        }
        if let Some(value) = self.show_prompt_scroll_indicator {
            state.show_prompt_scroll_indicator = value;
        }
        if self.editing_mode.is_some() {
            state.editing_mode_override = self.editing_mode;
        }
        state
    }
}
/// CLI color theme selection.
///
/// Serialized names are non-empty named built-in or external themes resolved by
/// the CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliTheme {
    /// Load a named built-in theme such as `tau-plain-dark`, `tau-plain-light`,
    /// or `tau-dpc`, or an external theme from `themes/<name>.json5`.
    Named(String),
}

impl Default for CliTheme {
    /// Returns the conservative terminal-palette-safe built-in.
    fn default() -> Self {
        Self::Named("tau-plain-dark".to_owned())
    }
}

impl CliTheme {
    /// Parses a user-authored theme name from `cli.yaml` or `TAU_THEME`.
    /// Leading and trailing whitespace is ignored, arbitrary non-empty names
    /// become [`CliTheme::Named`], and empty or whitespace-only input returns
    /// `None`.
    #[must_use]
    pub fn parse_name(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(Self::Named(trimmed.to_owned()))
    }

    /// Returns the selector name used for serialization and diagnostics.
    #[must_use]
    pub fn as_name(&self) -> &str {
        match self {
            Self::Named(name) => name,
        }
    }
}

impl<'de> Deserialize<'de> for CliTheme {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse_name(&value).ok_or_else(|| D::Error::custom("theme name must not be empty"))
    }
}

impl Serialize for CliTheme {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_name())
    }
}

/// How tool calls are rendered in the CLI transcript.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum ShowTools {
    /// Do not render tool calls.
    #[serde(rename = "off")]
    Off,
    /// Summarize tool calls once per agent turn.
    #[serde(rename = "summarize-turn")]
    SummarizeTurn,
    /// Summarize tool calls once per submitted prompt.
    #[serde(rename = "summarize-prompt")]
    SummarizePrompt,
    /// Render compact per-call chips.
    #[serde(rename = "compact")]
    Compact,
    /// Render full tool call input/output.
    #[serde(rename = "full")]
    #[default]
    Full,
}

impl ShowTools {
    /// Returns the canonical config/state string for this mode.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::SummarizeTurn => "summarize-turn",
            Self::SummarizePrompt => "summarize-prompt",
            Self::Compact => "compact",
            Self::Full => "full",
        }
    }

    /// Parses a config/state string.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "summarize-turn" => Some(Self::SummarizeTurn),
            "summarize-prompt" => Some(Self::SummarizePrompt),
            "compact" => Some(Self::Compact),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Which inter-agent messages are shown in the CLI transcript.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum ShowMessages {
    /// Hide these messages.
    #[serde(rename = "none")]
    None,
    /// Show summaries for messages involving this agent.
    #[serde(rename = "self-summary")]
    SelfSummary,
    /// Show full messages involving this agent.
    #[serde(rename = "self-full")]
    SelfFull,
    /// Show summaries for all such messages.
    #[serde(rename = "all-summary")]
    AllSummary,
    /// Show full text for all such messages.
    #[serde(rename = "all-full")]
    #[default]
    AllFull,
}

impl ShowMessages {
    /// Returns the canonical config/state string for this mode.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SelfSummary => "self-summary",
            Self::SelfFull => "self-full",
            Self::AllSummary => "all-summary",
            Self::AllFull => "all-full",
        }
    }

    /// Parses a config/state string into a message display mode.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "self-summary" => Some(Self::SelfSummary),
            "self-full" => Some(Self::SelfFull),
            "all-summary" => Some(Self::AllSummary),
            "all-full" => Some(Self::AllFull),
            _ => None,
        }
    }
}

/// Visibility mode for routine CLI lifecycle and status messages.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum ShowStatus {
    /// Show all routine startup lifecycle and status messages.
    #[serde(rename = "all")]
    #[default]
    All,
    /// Hide routine startup lifecycle/status messages while preserving
    /// important messages such as extension configuration errors.
    #[serde(rename = "minimal")]
    Minimal,
}

impl ShowStatus {
    /// Returns the canonical config/state string for this mode.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Minimal => "minimal",
        }
    }

    /// Parses a config/state string into a status display mode.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "all" => Some(Self::All),
            "minimal" => Some(Self::Minimal),
            _ => None,
        }
    }
}

impl Default for CliState {
    fn default() -> Self {
        Self {
            show_diff: false,
            show_thinking: true,
            show_turn_stats: false,
            redraw_counter: false,
            redraw_history_size: 2000,
            show_ui_io: false,
            show_tools: ShowTools::Full,
            show_codemode_tools: None,
            show_messages: ShowMessages::AllFull,
            show_internal_prompts: false,
            notice_level: tau_proto::NoticeLevel::Info,
            show_status: ShowStatus::All,
            show_prompt_scroll_indicator: true,
            configured_editing_mode: EditingMode::Default,
            editing_mode_override: None,
        }
    }
}

impl CliState {
    /// Resolves the persisted override before the configured editing mode.
    pub fn editing_mode(&self) -> EditingMode {
        self.editing_mode_override
            .unwrap_or(self.configured_editing_mode)
    }

    /// Load the persisted CLI state. Missing / malformed file → defaults.
    #[must_use]
    pub fn load(dirs: &TauDirs) -> Self {
        Self::load_with_default(dirs, Self::default())
    }

    /// Load the persisted CLI state, using `default` when state is missing or
    /// malformed. This lets static CLI config provide the initial values while
    /// `:set` changes still persist as runtime state.
    #[must_use]
    pub fn load_with_default(dirs: &TauDirs, default: Self) -> Self {
        let Some(dir) = dirs.state_dir.as_ref() else {
            return default;
        };
        let path = dir.join("cli.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return default;
        };
        match serde_json::from_str::<CliStatePatch>(&text) {
            Ok(patch) => patch.apply_to(default),
            Err(_) => default,
        }
    }

    /// Persist current state. Best-effort: a command never fails
    /// because the user's state dir is read-only, but failures are
    /// logged on stderr so a silently-resetting state dir is visible
    /// to the user.
    pub fn save(&self, dirs: &TauDirs) {
        let Some(dir) = dirs.state_dir.as_ref() else {
            return;
        };
        if let Err(error) = self.save_inner(dir) {
            eprintln!(
                "tau: failed to persist CLI state to {}: {error}",
                dir.join("cli.json").display()
            );
        }
    }

    fn save_inner(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("cli.json");
        let text = serde_json::to_string_pretty(self).map_err(path_std_io::Error::other)?;
        std::fs::write(path, text)
    }
}

// ---------------------------------------------------------------------------
// Harness settings
// ---------------------------------------------------------------------------

/// Global disabled-by-default policy for bounded Provider cache refreshes.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderCacheRefresh {
    /// Whether this harness may issue cache refresh work.
    pub enabled: bool,
    /// Maximum idle lifetime retained after a qualifying real response.
    pub max_idle_seconds: ProviderCacheMaxIdle,
}

/// Validated economic-idle horizon for automatic Provider cache refreshes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ProviderCacheMaxIdle(u64);

impl ProviderCacheMaxIdle {
    /// Construct a horizon in the inclusive range `1..=86_400`.
    pub fn new(seconds: u64) -> Result<Self, &'static str> {
        if !(1..=86_400).contains(&seconds) {
            return Err(
                "provider_cache_refresh.max_idle_seconds must be between 1 and 86400 seconds inclusive",
            );
        }
        Ok(Self(seconds))
    }

    /// Return the represented duration.
    #[must_use]
    pub fn duration(self) -> Duration {
        Duration::from_secs(self.0)
    }

    /// Return the validated integer value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for ProviderCacheMaxIdle {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let seconds = u64::deserialize(deserializer)?;
        Self::new(seconds).map_err(D::Error::custom)
    }
}

impl Default for ProviderCacheRefresh {
    fn default() -> Self {
        Self {
            enabled: false,
            max_idle_seconds: ProviderCacheMaxIdle(300),
        }
    }
}

/// Inclusive threshold policy for live agent-watch retry notifications.
///
/// The raw YAML threshold remains an unrestricted `u32`: zero disables
/// threshold suppression, while a nonzero value suppresses retries through that
/// attempt inclusively.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentWatchRetryNotificationPolicy {
    /// Largest live retry attempt included by the suppression threshold.
    threshold: u32,
}

impl AgentWatchRetryNotificationPolicy {
    /// Preserves a raw configuration threshold without changing its validity.
    #[must_use]
    pub const fn from_raw(threshold: u32) -> Self {
        Self { threshold }
    }

    /// Returns whether a live retry attempt is hidden from a watching agent.
    #[must_use]
    pub const fn suppresses(self, attempt: u32) -> bool {
        self.threshold != 0 && attempt <= self.threshold
    }
}

/// Validated millisecond delays for one harness-owned notification class.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(try_from = "NotificationDeliveryPolicyWire")]
pub struct NotificationDeliveryPolicy {
    /// Delay while the target is dispatchable and idle.
    idle: Duration,
    /// Delay while the target waits for any input or reports `Waiting`.
    wait_any: Duration,
    /// Delay while the target waits for one or more exact tool calls.
    wait_tool: Duration,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationDeliveryPolicyWire {
    /// Idle delay in integer milliseconds.
    idle_ms: u64,
    /// Wait-any delay in integer milliseconds.
    wait_any_ms: u64,
    /// Exact-tool-wait delay in integer milliseconds.
    wait_tool_ms: u64,
}

impl TryFrom<NotificationDeliveryPolicyWire> for NotificationDeliveryPolicy {
    type Error = String;

    fn try_from(raw: NotificationDeliveryPolicyWire) -> Result<Self, Self::Error> {
        if raw.wait_any_ms < raw.idle_ms || raw.wait_tool_ms < raw.wait_any_ms {
            return Err(
                "notification delivery delays must satisfy idle_ms <= wait_any_ms <= wait_tool_ms"
                    .to_owned(),
            );
        }
        let now = Instant::now();
        for (name, millis) in [
            ("idle_ms", raw.idle_ms),
            ("wait_any_ms", raw.wait_any_ms),
            ("wait_tool_ms", raw.wait_tool_ms),
        ] {
            if now.checked_add(Duration::from_millis(millis)).is_none() {
                return Err(format!(
                    "notification delivery {name} exceeds the monotonic clock range"
                ));
            }
        }
        Ok(Self {
            idle: Duration::from_millis(raw.idle_ms),
            wait_any: Duration::from_millis(raw.wait_any_ms),
            wait_tool: Duration::from_millis(raw.wait_tool_ms),
        })
    }
}

impl NotificationDeliveryPolicy {
    /// Validate and construct one integer-millisecond delivery policy.
    pub fn from_millis(idle_ms: u64, wait_any_ms: u64, wait_tool_ms: u64) -> Result<Self, String> {
        Self::try_from(NotificationDeliveryPolicyWire {
            idle_ms,
            wait_any_ms,
            wait_tool_ms,
        })
    }

    /// Returns the idle delay.
    #[must_use]
    pub const fn idle(self) -> Duration {
        self.idle
    }

    /// Returns the wait-any delay.
    #[must_use]
    pub const fn wait_any(self) -> Duration {
        self.wait_any
    }

    /// Returns the exact-tool-wait delay.
    #[must_use]
    pub const fn wait_tool(self) -> Duration {
        self.wait_tool
    }

    /// Return whether every runtime state selects immediate delivery.
    #[must_use]
    pub const fn is_immediate(self) -> bool {
        self.idle.is_zero() && self.wait_any.is_zero() && self.wait_tool.is_zero()
    }
}

/// Harness-owned delivery policy for every approved notification class.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NotificationDeliveryPolicies {
    /// Authenticated visible user prompts.
    pub user_prompt: NotificationDeliveryPolicy,
    /// Noninitial provider, work, long-wait, and lifecycle watch notifications.
    pub status: NotificationDeliveryPolicy,
    /// Ordinary agent messages and watched responses, unless source advice
    /// overrides it.
    pub agent_message: NotificationDeliveryPolicy,
    /// Accepted live canonical external-message facts.
    pub external_message: NotificationDeliveryPolicy,
}

/// Session startup decisions read from the top-level harness settings.
#[derive(Clone, Debug)]
pub struct HarnessStartup {
    /// Optional fleet settings, without secret material.
    pub sharing: Option<Sharing>,
    /// Reserve the optional harness `exec` tool before ordinary role policy.
    pub codemode: CodemodePolicy,
    /// Use only the parent shell's projected blob socket for this harness.
    pub use_forwarded_blobs: bool,
}

/// Monotonic scheduling policy for a live agent.
#[derive(Clone, Copy, Debug)]
pub struct AgentTiming {
    /// Minimum interval from a completed response to the next provider request.
    pub min_turn_time: Duration,
    /// Validated inclusive policy for activating-input wait timeouts.
    pub wait_timeout_bounds: WaitTimeoutBounds,
}

/// Harness/agent settings loaded from `harness.yaml`.
///
/// Has no `Default` impl on purpose — the baseline lives in
/// `config/built-in.harness.yaml` and is layered in by the loader. Use
/// [`HarnessSettings::built_in`] when you need a fresh, populated value in a
/// test or fallback.
#[derive(Clone, Debug)]
pub struct HarnessSettings {
    /// Session lifecycle presets for the canonical main agent's ordinary
    /// timers.
    pub timers: BTreeMap<String, tau_proto::timer_preset::TimerPreset>,
    /// Validated provider aliases retained for loaded-context selection.
    pub provider_aliases: crate::provider_aliases::ProviderAliases,
    /// Handlebars template used by the CLI to mint new session identifiers.
    pub session_id_template: String,
    /// Decisions applied when constructing the session.
    pub startup: HarnessStartup,
    /// Optional lifetime of inactive session state directories.
    pub session_retention: Option<RetentionDuration>,
    /// Optional inactivity period before the running session shuts down.
    pub session_idle_shutdown: Option<RetentionDuration>,
    /// How long completed delegates stay reachable while idle.
    pub agent_idle_unload: Option<RetentionDuration>,
    /// Optional lifetime of unreferenced durable agent transcripts.
    pub agent_retention: Option<RetentionDuration>,
    /// Optional lifetime of non-authoritative session diagnostic files.
    pub diagnostic_retention: Option<RetentionDuration>,
    /// Optional lifetime of shared original-byte blobs since last explicit
    /// put.
    pub blob_retention: Option<RetentionDuration>,
    /// Stored and expanded blob byte limits, independently configurable.
    pub blob_limits: tau_proto::BlobLimits,
    /// Session-level advisory notices and directional remote-session access
    /// policy.
    pub inter_session: InterSessionPolicy,
    /// Independent policies for full histories and derived trace projections.
    pub agent_history: AgentHistoryPolicies,
    /// Whether a newly spawned interactive harness greets its initial UI with
    /// the Tau onboarding notice.
    pub show_introduction_notice: bool,
    /// Timing policy for agent requests and waits.
    pub agent_timing: AgentTiming,
    /// Inclusive policy for suppressing live agent-watch retry notifications.
    pub agent_watch_retry_notification_threshold: AgentWatchRetryNotificationPolicy,
    /// Bounded runtime-only prompt-injected notification delivery delays.
    pub notification_delivery: NotificationDeliveryPolicies,
    /// Disabled-by-default bounded Provider cache refresh policy.
    pub provider_cache_refresh: ProviderCacheRefresh,
    /// Global isolation and launcher policy for supervised extensions.
    pub extension_launch: ExtensionLaunchPolicy,

    /// Extension table, keyed by name. Built-in entries (`provider-builtin`,
    /// `core-shell`) come pre-baked at the harness level; anything the
    /// user writes here overrides those per-field, or adds a new
    /// extension.
    ///
    /// Example `harness.yaml`:
    /// ```yaml
    /// extensions:
    ///   core-shell:
    ///     enable: false
    ///   provider-builtin:
    ///     prefix: ["ssh", "user@host"]
    ///     cwd: "/srv/tau-provider"
    ///   mything:
    ///     command: ["/usr/local/bin/my-tau-ext"]
    /// ```
    pub extensions: HashMap<String, ExtensionEntry>,

    /// Explicit process startup selection transported by CLI `--role`, never a
    /// configuration default or session-main designation.
    pub startup_role: Option<String>,

    /// Harness-owned role defaults. Each role is a partial set of model
    /// settings; missing fields use provider/model fallbacks for the selected
    /// provider-published model.
    pub roles: HashMap<String, AgentRole>,

    /// Ordered role groups used by the CLI for structured role navigation.
    /// Role names remain globally unique; groups provide shared defaults for
    /// their `roles` entries and affect presentation and keyboard cycling.
    /// The group list preserves config order; role presentation inside a group
    /// is sorted later by each role's `order` and then role name.
    pub role_groups: Vec<RoleGroup>,

    /// Agent-global prompt fragments from harness config. Loaded settings also
    /// fold these into every role's prompt fragments; this field preserves the
    /// global source list for inspection and future config tooling.
    pub prompt_fragments: Vec<RolePromptFragment>,

    /// Agent-global required skill names applied to every role.
    pub required_skills: Vec<tau_proto::SkillName>,

    /// Agent-global named context-size alerts applied to every role.
    pub context_size_alerts: BTreeMap<String, ContextSizeAlert>,

    /// User-configured prompt templates exposed in the CLI as `:prompt import
    /// template <id>`. Map keys are non-empty ids with no whitespace so they
    /// can be addressed unambiguously from the command.
    pub custom_prompts: Vec<CustomPrompt>,

    /// Harness-owned declarative policy applied to tool tags before role
    /// overrides.
    pub tool_policy: ToolPolicy,

    /// Handlebars template used to mint new durable agent identifiers.
    pub agent_id_template: String,

    /// Optional Handlebars template used to name newly created agents.
    pub agent_display_name_template: Option<String>,
}

/// Receiving-harness authority for two different uses of agent history.
#[derive(Clone, Debug)]
pub struct AgentHistoryPolicies {
    /// Additional writer projects accepted when loading a complete agent.
    pub load: AgentLoadPolicy,
    /// Additional writer projects visible to a scoped trace export.
    pub trace_export: AgentTraceExportPolicy,
}

/// Grants for loading complete agent histories into the receiving project.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentLoadPolicy {
    /// Additional canonical writer roots accepted alongside the startup
    /// project.
    pub allow_project_roots: Vec<crate::inter_session_policy::ProjectRootGlob>,
}

pub use crate::trace_policy::AgentTraceExportPolicy;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HarnessSettingsWire {
    sharing: Option<Sharing>,
    /// Optional map of configured reminders by ordinary timer ID.
    #[serde(default)]
    timers: BTreeMap<String, tau_proto::timer_preset::TimerPreset>,
    /// Handlebars template for automatically generated session identifiers.
    session_id_template: String,
    /// Opt-in harness registration; other tools may use `exec` by default.
    #[serde(default)]
    codemode: CodemodePolicy,
    /// Optional whole-session directory retention.
    session_retention: Option<RetentionDuration>,
    /// Optional runtime inactivity period before session shutdown.
    session_idle_shutdown: Option<RetentionDuration>,
    /// How long completed delegates stay reachable while idle.
    agent_idle_unload: Option<RetentionDuration>,
    /// Optional unreferenced durable-agent retention.
    agent_retention: Option<RetentionDuration>,
    /// Optional non-authoritative session diagnostic retention.
    diagnostic_retention: Option<RetentionDuration>,
    /// Independent original-byte blob retention policy.
    blob_retention: Option<RetentionDuration>,
    /// Explicit namespace selection, independent of the ambient environment.
    #[serde(default)]
    use_forwarded_blobs: bool,
    /// Bounded startup policy propagated to blob consumers.
    #[serde(default)]
    blob_limits: tau_proto::BlobLimits,
    /// Directional remote-session project-root policy.
    #[serde(default)]
    inter_session: InterSessionPolicy,
    #[serde(default)]
    agent_load: AgentLoadPolicy,
    #[serde(default)]
    agent_trace_export: AgentTraceExportPolicy,
    /// Whether to show Tau's onboarding notice to the initial UI.
    show_introduction_notice: bool,
    /// Lowest effective activating-input wait timeout in whole minutes.
    wait_timeout_minimum_minutes: u64,
    /// Highest effective activating-input wait timeout in whole minutes.
    wait_timeout_maximum_minutes: u64,
    /// Largest provider retry attempt hidden from watching agents.
    agent_watch_retry_notification_threshold: u32,
    /// Minimum delay from a provider response to the next request for the same
    /// agent.
    min_turn_time_ms: u32,
    /// Bounded runtime-only prompt-injected notification delivery delays.
    notification_delivery: NotificationDeliveryPolicies,
    /// Disabled-by-default bounded Provider cache refresh policy.
    #[serde(default)]
    provider_cache_refresh: ProviderCacheRefresh,
    // Preserve the existing top-level YAML keys. Unknown keys are rejected
    // by this outer wire type after the launch policy claims its keys.
    #[serde(flatten)]
    extension_launch: ExtensionLaunchPolicy,
    /// Configured extension entries.
    extensions: HashMap<String, ExtensionEntry>,
    #[serde(default)]
    /// User-defined prompt text keyed by prompt identifier.
    custom_prompts: BTreeMap<String, String>,
    #[serde(default)]
    /// Harness-wide declarative tool policy.
    tool_policy: ToolPolicy,
    /// Agent defaults and role groups.
    agents: AgentsSettings,
    /// Startup-loaded reference aliases. The loader retains provider aliases
    /// for context selection and resolves model suffixes after role replay.
    #[serde(default, rename = "aliases")]
    _aliases: ModelReferenceAliases,
    /// Named, opt-in patches. The loader consumes these before returning the
    /// effective settings, so they never enter [`HarnessSettings`].
    #[serde(default, rename = "profiles")]
    _profiles: BTreeMap<String, HarnessProfile>,
    /// Base-layer fallback profile selection. The loader consumes this before
    /// applying a profile, so it never enters [`HarnessSettings`].
    #[serde(default, rename = "default_profile")]
    _default_profile: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentsSettings {
    /// Whether roles default to enabled before group and role overrides apply.
    ///
    /// Omission keeps the built-in enabled baseline. Explicit `null` clears
    /// this patch and leaves the role's default behavior in effect.
    #[serde(default = "agent_enable_default", deserialize_with = "present_option")]
    enable: Option<Option<bool>>,
    /// Whether roles default to appearing in the built-in delegate-role
    /// catalog.
    ///
    /// Omission retains the visible baseline. Explicit `null` clears this patch
    /// and leaves the role's default presentation behavior in effect.
    #[serde(default = "agent_visible_default", deserialize_with = "present_option")]
    visible: Option<Option<bool>>,

    id_template: String,
    #[serde(default)]
    display_name_template: Option<String>,
    #[serde(default)]
    prompt_fragments: Vec<RolePromptFragment>,
    #[serde(default)]
    required_skills: Vec<tau_proto::SkillName>,
    #[serde(default)]
    disable_tool_tags: Option<Vec<ToolTagPattern>>,
    #[serde(default)]
    enable_tool_tags: Option<Vec<ToolTagPattern>>,
    #[serde(default)]
    disable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,
    #[serde(default)]
    enable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,
    #[serde(default)]
    disable_tools: Option<Vec<ToolName>>,
    #[serde(default)]
    enable_tools: Option<Vec<ToolName>>,
    /// Provider settings that default every role before group and role patches.
    #[serde(default, deserialize_with = "present_option")]
    model: Option<Option<ModelId>>,
    #[serde(default, deserialize_with = "present_option")]
    effort: Option<Option<ConfiguredReasoningIntent>>,
    #[serde(default, deserialize_with = "present_option")]
    verbosity: Option<Option<ConfiguredRoleSetting<tau_proto::Verbosity>>>,
    #[serde(default, deserialize_with = "present_option")]
    thinking_summary: Option<Option<ConfiguredRoleSetting<tau_proto::ThinkingSummary>>>,
    #[serde(default, deserialize_with = "present_option")]
    service_tier: Option<Option<tau_proto::ServiceTier>>,
    #[serde(default, deserialize_with = "present_option")]
    inference_compaction: Option<Option<RoleCompaction>>,
    #[serde(default)]
    compactions: BTreeMap<String, CompactionPolicyPatch>,
    /// Agent-global alert patches applied before group and role settings.
    #[serde(default)]
    context_size_alerts: BTreeMap<String, ContextSizeAlertPatch>,
    #[serde(default)]
    role_groups: RawRoleGroups,
    /// Logical web capability defaults applied to every role.
    #[serde(default)]
    web_tools: RawWebToolsPolicy,
}

impl<'de> Deserialize<'de> for HarnessSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = HarnessSettingsWire::deserialize(deserializer)?;
        wire.extension_launch.validate().map_err(D::Error::custom)?;
        for extension_name in wire.extensions.keys() {
            validate_extension_name(extension_name).map_err(D::Error::custom)?;
        }
        let agent_defaults = wire.agents.role_defaults();
        let wait_timeout_bounds = WaitTimeoutBounds::from_raw(
            wire.wait_timeout_minimum_minutes,
            wire.wait_timeout_maximum_minutes,
        )
        .map_err(D::Error::custom)?;
        tau_proto::timer_preset::validate_timer_presets(&wire.timers).map_err(D::Error::custom)?;
        let mut settings = Self {
            timers: wire.timers,
            provider_aliases: Default::default(),
            session_id_template: wire.session_id_template,
            startup: HarnessStartup {
                sharing: wire.sharing,
                codemode: wire.codemode,
                use_forwarded_blobs: wire.use_forwarded_blobs,
            },
            session_retention: wire.session_retention,
            session_idle_shutdown: wire.session_idle_shutdown,
            agent_idle_unload: wire.agent_idle_unload,
            agent_retention: wire.agent_retention,
            diagnostic_retention: wire.diagnostic_retention,
            blob_retention: wire.blob_retention,
            blob_limits: wire.blob_limits,
            inter_session: wire.inter_session,
            agent_history: AgentHistoryPolicies {
                load: wire.agent_load,
                trace_export: wire.agent_trace_export,
            },
            show_introduction_notice: wire.show_introduction_notice,
            agent_timing: AgentTiming {
                min_turn_time: Duration::from_millis(wire.min_turn_time_ms.into()),
                wait_timeout_bounds,
            },
            agent_watch_retry_notification_threshold: AgentWatchRetryNotificationPolicy::from_raw(
                wire.agent_watch_retry_notification_threshold,
            ),
            notification_delivery: wire.notification_delivery,
            provider_cache_refresh: wire.provider_cache_refresh,
            extension_launch: wire.extension_launch,
            extensions: wire.extensions,
            startup_role: None,
            roles: HashMap::new(),
            role_groups: Vec::new(),
            prompt_fragments: wire.agents.prompt_fragments,
            required_skills: wire.agents.required_skills,
            context_size_alerts: BTreeMap::new(),
            custom_prompts: custom_prompt_map_to_vec(wire.custom_prompts),
            tool_policy: wire.tool_policy,
            agent_id_template: wire.agents.id_template,
            agent_display_name_template: wire.agents.display_name_template,
        };
        let mut effective_agent_defaults = AgentRole::default();
        effective_agent_defaults.apply_patch(&agent_defaults);
        settings.apply_agent_defaults_to_roles(&agent_defaults);
        settings.apply_context_size_alert_overrides(wire.agents.context_size_alerts);
        settings
            .apply_role_group_overrides(wire.agents.role_groups, &effective_agent_defaults)
            .map_err(D::Error::custom)?;
        validate_custom_prompts(&settings.custom_prompts).map_err(D::Error::custom)?;
        settings.remove_disabled_roles();
        // The layered loader replays role sources with domain-specific merge
        // semantics after this generic deserialization step. Validate the
        // main-role uniqueness only after that replay has produced the final
        // effective roles.
        settings
            .validate_context_size_alerts()
            .map_err(D::Error::custom)?;
        settings.validate_web_tools().map_err(D::Error::custom)?;
        Ok(settings)
    }
}

/// Declarative harness-owned tool policy loaded from `tool_policy` config.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ToolPolicy {
    /// Exact registered tool names restricted to the committed, available
    /// canonical session main. This final veto cannot be overridden by roles.
    pub canonical_main_only: Vec<ToolName>,
    /// Optional global shell edit implementation override. `None` uses the
    /// selected model's declared preference, or exact-text except for ChatGPT.
    #[serde(default, deserialize_with = "deserialize_shell_tool_style")]
    pub default_shell_tool_style: Option<ShellToolStyle>,
    /// Rules keyed by stable names so higher-precedence config can override or
    /// disable built-in behavior.
    pub rules: IndexMap<String, ToolPolicyRule>,
}

/// One provider-visible shell editing surface selected before role controls.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum ShellToolStyle {
    /// Use the Custom/Text Codex patch surface.
    Codex,
    /// Use Tau's line-coordinate editor.
    Edit,
    /// Use exact snapshot-based text replacement.
    Replace,
}

/// Deserializes an optional style, treating whitespace-only text as a reset.
fn deserialize_shell_tool_style<'de, D>(deserializer: D) -> Result<Option<ShellToolStyle>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some("codex") => Ok(Some(ShellToolStyle::Codex)),
        Some("edit") => Ok(Some(ShellToolStyle::Edit)),
        Some("replace") => Ok(Some(ShellToolStyle::Replace)),
        Some(_) => Err(D::Error::custom(
            "tool_policy.default_shell_tool_style must be codex, edit, or replace",
        )),
    }
}

/// One declarative tool policy rule evaluated against model/tool tags.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ToolPolicyRule {
    /// Whether this rule participates in evaluation. Defaults to true.
    pub enable: bool,
    /// Priority used before rule name for deterministic evaluation order.
    pub priority: i32,
    /// Optional model-side match conditions. Missing or empty means always.
    pub when: ToolPolicyWhen,
    /// Tool tag patterns disabled first when the rule matches.
    pub disable_tool_tags: Vec<ToolTagPattern>,
    /// Tool tag patterns enabled after disables when the rule matches.
    pub enable_tool_tags: Vec<ToolTagPattern>,
}

impl Default for ToolPolicyRule {
    fn default() -> Self {
        Self {
            enable: true,
            priority: 0,
            when: ToolPolicyWhen::default(),
            disable_tool_tags: Vec::new(),
            enable_tool_tags: Vec::new(),
        }
    }
}

/// Model tag predicates controlling when a tool policy rule applies.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ToolPolicyWhen {
    /// Required model tag patterns; all listed patterns must match at least one
    /// selected model tag.
    pub model_tags: Vec<ModelTagPattern>,
}

/// Exact or terminal-prefix pattern over provider-published model tags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ModelTagPattern(TagPattern);

impl ModelTagPattern {
    /// Returns true when this pattern matches one selected model tag.
    pub fn matches(&self, tag: &ModelTag) -> bool {
        self.0.matches(tag.as_str())
    }
}

impl<'de> Deserialize<'de> for ModelTagPattern {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        TagPattern::parse(&text, |candidate| ModelTag::try_new(candidate).is_some())
            .map(Self)
            .map_err(D::Error::custom)
    }
}

/// Exact or terminal-prefix pattern over extension-published tool tags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ToolTagPattern(TagPattern);

impl ToolTagPattern {
    /// Returns true when this pattern matches one extension-published tool tag.
    pub fn matches(&self, tag: &ToolTag) -> bool {
        self.0.matches(tag.as_str())
    }
}

impl<'de> Deserialize<'de> for ToolTagPattern {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        TagPattern::parse(&text, |candidate| ToolTag::try_new(candidate).is_some())
            .map(Self)
            .map_err(D::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TagPattern {
    text: String,
    prefix_len: Option<usize>,
}

impl TagPattern {
    fn parse(text: &str, valid_exact: impl Fn(&str) -> bool) -> Result<Self, String> {
        if let Some(star) = text.find('*') {
            if star != text.len() - 1 || text.matches('*').count() != 1 {
                return Err(format!(
                    "tag pattern `{text}` may only use `*` as a terminal prefix wildcard"
                ));
            }
            let prefix = &text[..star];
            if prefix.is_empty() || !prefix.ends_with(':') {
                return Err(format!(
                    "tag pattern `{text}` wildcard must follow a non-empty colon prefix"
                ));
            }
            let sentinel = format!("{prefix}x");
            if !valid_exact(&sentinel) {
                return Err(format!("tag pattern `{text}` has an invalid tag prefix"));
            }
            Ok(Self {
                text: text.to_owned(),
                prefix_len: Some(prefix.len()),
            })
        } else if valid_exact(text) {
            Ok(Self {
                text: text.to_owned(),
                prefix_len: None,
            })
        } else {
            Err(format!("tag pattern `{text}` is not a valid tag"))
        }
    }

    fn matches(&self, tag: &str) -> bool {
        match self.prefix_len {
            Some(prefix_len) => tag.starts_with(&self.text[..prefix_len]),
            None => tag == self.text,
        }
    }
}

impl Serialize for TagPattern {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.text)
    }
}

#[derive(Deserialize)]
struct HarnessRoleOverrides {
    // This narrower pass extracts only agent role metadata after the main
    // harness settings layer has already validated the full schema. Leave
    // unrelated fields permissive here so `agents.id_template`, future
    // non-role agent settings, and unrelated top-level fields do not need
    // duplicate ignore entries in this replay-only wire type.
    #[serde(default)]
    agents: HarnessAgentRoleOverrides,
}

/// Startup-only aliases for the two components of configured model references.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct ModelReferenceAliases {
    /// Exact provider-name aliases.
    providers: BTreeMap<ProviderName, crate::provider_aliases::ProviderAliasTargets>,
    /// Exact model-name suffix aliases.
    models: BTreeMap<ModelName, ModelName>,
}

/// Narrow extraction view used to discard aliases before runtime settings.
#[derive(Default, Deserialize)]
#[serde(default)]
struct HarnessAliasesWire {
    /// Effective startup-only aliases.
    aliases: ModelReferenceAliases,
}

/// Raw, selected-profile patches kept separate from effective harness settings.
///
/// Profiles deliberately expose only the session inter-session policy, codemode
/// opt-in, startup default role, role metadata, the global extension Tau-state
/// access default, extension enablement, arbitrary extension-owned config
/// patches, preset timers, and additive canonical-main tool restrictions.
/// Supported settings compose through their normal layering rules without
/// making a profile a second copy of the complete harness schema.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HarnessProfile {
    /// Replacement policy for selecting the built-in `exec` interface by model.
    codemode: Option<CodemodePolicy>,
    /// Default Tau-state presentation for supervised extension instances.
    tau_state_access: Option<TauStateAccess>,
    /// Session inter-session policy patch.
    inter_session: Option<HarnessProfileInterSessionPolicy>,
    /// Agent defaults, role groups, and per-role patches.
    agents: HarnessProfileAgentOverrides,
    /// Startup-only provider/model aliases changed by this profile.
    aliases: ModelReferenceAliases,
    /// Timer fields merge before the effective preset map is deserialized and
    /// validated.
    timers: serde_json::Map<String, serde_json::Value>,
    /// Enablement and extension-owned config patches for normally resolved
    /// extensions, including built-ins.
    extensions: BTreeMap<String, HarnessProfileExtension>,
    /// Add-only tool restrictions replayed outside generic YAML array layering.
    tool_policy: HarnessProfileToolPolicy,
}

/// The narrow, add-only tool policy supported by configuration profiles.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HarnessProfileToolPolicy {
    /// Exact registered tool names requiring the available canonical session
    /// main.
    canonical_main_only: Vec<ToolName>,
}

/// Presence-aware inter-session policy fields supported by one profile.
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct HarnessProfileInterSessionPolicy {
    /// Patch each direction independently; omitted keys inherit.
    #[serde(skip_serializing_if = "Option::is_none")]
    permissions: Option<ProfilePermissions>,
    /// Exact-worker peer review policy patch.
    #[serde(skip_serializing_if = "Option::is_none")]
    review_direct_messages: Option<bool>,
    /// Outgoing advisory text patch, or an explicit clear.
    #[serde(
        deserialize_with = "present_option",
        skip_serializing_if = "Option::is_none"
    )]
    outgoing_notice: Option<Option<tau_proto::InterSessionNotice>>,
    /// Incoming advisory text patch, or an explicit clear.
    #[serde(
        deserialize_with = "present_option",
        skip_serializing_if = "Option::is_none"
    )]
    incoming_notice: Option<Option<tau_proto::InterSessionNotice>>,
    /// Remote project-root allowlist patch, or a reset.
    #[serde(
        deserialize_with = "present_option",
        skip_serializing_if = "Option::is_none"
    )]
    allow_project_roots: Option<Option<Vec<crate::inter_session_policy::ProjectRootGlob>>>,
    /// Remote project-root denylist patch, or a no-veto reset.
    #[serde(
        deserialize_with = "present_option",
        skip_serializing_if = "Option::is_none"
    )]
    deny_project_roots: Option<Option<Vec<crate::inter_session_policy::ProjectRootGlob>>>,
}

/// Retain explicit clears through selected profile replay.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct ProfilePermissions {
    #[serde(
        deserialize_with = "present_option",
        skip_serializing_if = "Option::is_none"
    )]
    outgoing: Option<Option<Vec<crate::trace_policy::ProjectPairRule>>>,
    #[serde(
        deserialize_with = "present_option",
        skip_serializing_if = "Option::is_none"
    )]
    incoming: Option<Option<Vec<crate::trace_policy::ProjectPairRule>>>,
}

/// The supported agent portion of one configuration profile.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HarnessProfileAgentOverrides {
    /// Default enablement patch applied to every role.
    #[serde(deserialize_with = "present_option")]
    enable: Option<Option<bool>>,
    /// Default built-in delegate-role catalog visibility applied to every role.
    #[serde(deserialize_with = "present_option")]
    visible: Option<Option<bool>>,
    /// Role groups and their member role patches.
    role_groups: RawRoleGroups,
    /// Global prompt fragments applied to every role.
    prompt_fragments: Vec<RolePromptFragment>,
    /// Global required skills applied to every role.
    required_skills: Vec<tau_proto::SkillName>,
    /// Tool-policy selectors inherited by every role in this profile.
    disable_tool_tags: Option<Vec<ToolTagPattern>>,
    enable_tool_tags: Option<Vec<ToolTagPattern>>,
    disable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,
    enable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,
    disable_tools: Option<Vec<ToolName>>,
    enable_tools: Option<Vec<ToolName>>,
    /// Default model patch.
    #[serde(default, deserialize_with = "present_option")]
    model: Option<Option<ModelId>>,
    /// Default effort patch.
    #[serde(default, deserialize_with = "present_option")]
    effort: Option<Option<ConfiguredReasoningIntent>>,
    /// Default verbosity patch.
    #[serde(default, deserialize_with = "present_option")]
    verbosity: Option<Option<ConfiguredRoleSetting<tau_proto::Verbosity>>>,
    /// Default thinking-summary patch.
    #[serde(default, deserialize_with = "present_option")]
    thinking_summary: Option<Option<ConfiguredRoleSetting<tau_proto::ThinkingSummary>>>,
    /// Default service-tier patch.
    #[serde(default, deserialize_with = "present_option")]
    service_tier: Option<Option<tau_proto::ServiceTier>>,
    /// Default provider-inline compaction patch.
    #[serde(default, deserialize_with = "present_option")]
    inference_compaction: Option<Option<RoleCompaction>>,
    /// Default named standalone compaction patches.
    #[serde(default)]
    compactions: BTreeMap<String, CompactionPolicyPatch>,
    /// Global named context-size alert patches.
    context_size_alerts: BTreeMap<String, ContextSizeAlertPatch>,
    /// Logical web capability policy patch.
    #[serde(default)]
    web_tools: Option<RawWebToolsPolicy>,
}

impl From<HarnessProfileAgentOverrides> for HarnessAgentRoleOverrides {
    fn from(profile: HarnessProfileAgentOverrides) -> Self {
        Self {
            enable: profile.enable,
            visible: profile.visible,
            role_groups: profile.role_groups,
            prompt_fragments: profile.prompt_fragments,
            required_skills: profile.required_skills,
            disable_tool_tags: profile.disable_tool_tags,
            enable_tool_tags: profile.enable_tool_tags,
            disable_tool_groups: profile.disable_tool_groups,
            enable_tool_groups: profile.enable_tool_groups,
            disable_tools: profile.disable_tools,
            enable_tools: profile.enable_tools,
            model: profile.model,
            effort: profile.effort,
            verbosity: profile.verbosity,
            thinking_summary: profile.thinking_summary,
            service_tier: profile.service_tier,
            inference_compaction: profile.inference_compaction,
            compactions: profile.compactions,
            context_size_alerts: profile.context_size_alerts,
            web_tools: profile.web_tools,
        }
    }
}

/// One profile's overrides for an existing extension.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HarnessProfileExtension {
    /// Whether the named base extension should run.
    enable: Option<bool>,
    /// Argv wrapper; omission inherits and explicit null clears.
    #[serde(deserialize_with = "present_option")]
    prefix: Option<Option<Vec<String>>>,
    /// Arbitrary extension-owned configuration patch.
    config: Option<serde_json::Value>,
}

/// Top-level base configuration used only to select a fallback profile.
///
/// This intentionally does not deserialize the effective harness schema:
/// selection must finish before any selected-profile patch is considered.
#[derive(Default, Deserialize)]
#[serde(default)]
struct HarnessDefaultProfile {
    /// Named profile selected when no CLI or environment selector is present.
    default_profile: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct HarnessAgentRoleOverrides {
    /// Agent-global role enablement patch replayed before group and role
    /// patches.
    #[serde(deserialize_with = "present_option")]
    enable: Option<Option<bool>>,
    /// Agent-global built-in delegate-role catalog visibility patch replayed
    /// before group and role patches.
    #[serde(deserialize_with = "present_option")]
    visible: Option<Option<bool>>,

    role_groups: RawRoleGroups,

    prompt_fragments: Vec<RolePromptFragment>,

    required_skills: Vec<tau_proto::SkillName>,
    disable_tool_tags: Option<Vec<ToolTagPattern>>,
    enable_tool_tags: Option<Vec<ToolTagPattern>>,
    disable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,
    enable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,
    disable_tools: Option<Vec<ToolName>>,
    enable_tools: Option<Vec<ToolName>>,
    #[serde(default, deserialize_with = "present_option")]
    model: Option<Option<ModelId>>,
    #[serde(default, deserialize_with = "present_option")]
    effort: Option<Option<ConfiguredReasoningIntent>>,
    #[serde(default, deserialize_with = "present_option")]
    verbosity: Option<Option<ConfiguredRoleSetting<tau_proto::Verbosity>>>,
    #[serde(default, deserialize_with = "present_option")]
    thinking_summary: Option<Option<ConfiguredRoleSetting<tau_proto::ThinkingSummary>>>,
    #[serde(default, deserialize_with = "present_option")]
    service_tier: Option<Option<tau_proto::ServiceTier>>,
    #[serde(default, deserialize_with = "present_option")]
    inference_compaction: Option<Option<RoleCompaction>>,
    #[serde(default)]
    compactions: BTreeMap<String, CompactionPolicyPatch>,
    /// Agent-global alert patches replayed through domain-specific role
    /// merging.
    context_size_alerts: BTreeMap<String, ContextSizeAlertPatch>,
    /// Agent-global logical web capability policy patch.
    #[serde(default)]
    web_tools: Option<RawWebToolsPolicy>,
}

impl AgentsSettings {
    /// Returns agent defaults that apply before group and role patches.
    fn role_defaults(&self) -> AgentRolePatch {
        AgentRolePatch {
            enable: self.enable,
            visible: self.visible,
            model: self.model.clone(),
            effort: self.effort,
            verbosity: self.verbosity,
            thinking_summary: self.thinking_summary,
            service_tier: self.service_tier,
            inference_compaction: self.inference_compaction,
            compactions: self.compactions.clone(),
            disable_tool_tags: self.disable_tool_tags.clone(),
            enable_tool_tags: self.enable_tool_tags.clone(),
            disable_tool_groups: self.disable_tool_groups.clone(),
            enable_tool_groups: self.enable_tool_groups.clone(),
            disable_tools: self.disable_tools.clone(),
            enable_tools: self.enable_tools.clone(),
            web_tools: Some(self.web_tools.clone()),
            ..AgentRolePatch::default()
        }
    }
}

impl HarnessAgentRoleOverrides {
    /// Returns agent defaults that apply before group and role patches.
    fn role_defaults(&self) -> AgentRolePatch {
        AgentRolePatch {
            enable: self.enable,
            visible: self.visible,
            model: self.model.clone(),
            effort: self.effort,
            verbosity: self.verbosity,
            thinking_summary: self.thinking_summary,
            service_tier: self.service_tier,
            inference_compaction: self.inference_compaction,
            compactions: self.compactions.clone(),
            disable_tool_tags: self.disable_tool_tags.clone(),
            enable_tool_tags: self.enable_tool_tags.clone(),
            disable_tool_groups: self.disable_tool_groups.clone(),
            enable_tool_groups: self.enable_tool_groups.clone(),
            disable_tools: self.disable_tools.clone(),
            enable_tools: self.enable_tools.clone(),
            web_tools: self.web_tools.clone(),
            ..AgentRolePatch::default()
        }
    }
}

/// One saved prompt template exposed through `:prompt import template <id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomPrompt {
    /// Stable command argument used to select the prompt. Must be non-empty
    /// and contain no whitespace.
    pub id: String,
    /// Prompt text inserted into the editable CLI prompt buffer. Must be
    /// non-empty; users can still edit it before submission.
    pub text: String,
}

fn custom_prompt_map_to_vec(prompts: BTreeMap<String, String>) -> Vec<CustomPrompt> {
    prompts
        .into_iter()
        .map(|(id, text)| CustomPrompt { id, text })
        .collect()
}

fn validate_custom_prompts(prompts: &[CustomPrompt]) -> Result<(), String> {
    for prompt in prompts {
        if prompt.id.is_empty() {
            return Err("custom prompt id must not be empty".to_owned());
        }
        if prompt.id.split_whitespace().count() != 1 || prompt.id.trim() != prompt.id {
            return Err(format!(
                "custom prompt id `{}` must not contain whitespace",
                prompt.id
            ));
        }
        if prompt.text.is_empty() {
            return Err(format!(
                "custom prompt `{}` text must not be empty",
                prompt.id
            ));
        }
    }
    Ok(())
}

/// One ordered group in the role navigation palette.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoleGroup {
    /// Stable group name from `agents.role_groups.<name>`.
    pub name: String,
    /// Globally unique role names in this group, in config declaration order.
    pub roles: Vec<String>,
}

type RawRoleGroups = IndexMap<String, RawRoleGroup>;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawRoleGroup {
    #[serde(deserialize_with = "present_option")]
    enable: Option<Option<bool>>,
    #[serde(deserialize_with = "present_option")]
    visible: Option<Option<bool>>,
    #[serde(deserialize_with = "present_option")]
    order: Option<Option<i64>>,
    #[serde(deserialize_with = "present_option")]
    description: Option<Option<String>>,
    #[serde(deserialize_with = "present_option")]
    model: Option<Option<ModelId>>,
    #[serde(deserialize_with = "present_option")]
    effort: Option<Option<ConfiguredReasoningIntent>>,
    #[serde(deserialize_with = "present_option")]
    verbosity: Option<Option<ConfiguredRoleSetting<tau_proto::Verbosity>>>,
    #[serde(deserialize_with = "present_option")]
    thinking_summary: Option<Option<ConfiguredRoleSetting<tau_proto::ThinkingSummary>>>,
    #[serde(deserialize_with = "present_option")]
    service_tier: Option<Option<tau_proto::ServiceTier>>,
    #[serde(deserialize_with = "present_option")]
    inference_compaction: Option<Option<RoleCompaction>>,
    compactions: BTreeMap<String, CompactionPolicyPatch>,
    /// Group-default alert patches applied to every member role.
    context_size_alerts: BTreeMap<String, ContextSizeAlertPatch>,

    prompt_fragments: Option<Vec<RolePromptFragment>>,
    #[serde(deserialize_with = "present_option")]
    prompt_override: Option<Option<String>>,
    #[serde(deserialize_with = "present_option")]
    tools: Option<Option<Vec<ToolName>>>,

    disable_tool_tags: Option<Vec<ToolTagPattern>>,

    enable_tool_tags: Option<Vec<ToolTagPattern>>,

    disable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,

    enable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,

    disable_tools: Option<Vec<ToolName>>,

    enable_tools: Option<Vec<ToolName>>,

    required_skills: Option<Vec<tau_proto::SkillName>>,
    /// Exact model-visible tools required by every role in this group.
    required_tools: Option<Vec<ToolName>>,
    /// Group-default logical web capability policy patch.
    web_tools: Option<RawWebToolsPolicy>,
    roles: IndexMap<String, AgentRolePatch>,
}

// Role patches must distinguish three scalar states during layered merges:
// absent means inherit the lower-precedence value, `null` means clear it, and a
// concrete value replaces it. Tool-policy selector lists use `Option<Vec<_>>`:
// absence inherits, `[]` clears, and nonempty lists append unique entries.
// Other replacement lists can be cleared with `[]`. `tools` is a
// nullable replacement list: `tools: null` clears an inherited allow-list back
// to default tool behavior, while `tools: []` sets an explicit empty
// allow-list. Prompt fragments, required skills, and required tools are the
// exceptions and remain additive when present.
///
/// Model-facing scalar settings additionally accept a saturating relative
/// adjustment. Resolution always produces the existing absolute role value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConfiguredRoleSetting<T> {
    /// A concrete setting replaces the inherited value.
    Absolute(T),
    /// Adjusts the inherited value by validated saturating levels.
    Relative(tau_proto::UiRoleSettingAdjustment),
}

/// Absolute portable reasoning intent or an exact relative intensity change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConfiguredReasoningIntent {
    /// A concrete portable intent replaces the inherited value.
    Absolute(tau_proto::ReasoningIntent),
    /// An exact signed-millionth change adjusts inherited portable intent.
    Relative(tau_proto::ReasoningIntensityDelta),
}

impl<'de> Deserialize<'de> for ConfiguredReasoningIntent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Text(String),
            Value(tau_proto::ReasoningIntent),
        }

        fn absolute<E: serde::de::Error>(
            value: tau_proto::ReasoningIntent,
        ) -> Result<ConfiguredReasoningIntent, E> {
            if let tau_proto::ReasoningIntent::Intensity(intensity) = value
                && !intensity.is_nominal()
            {
                return Err(E::custom(
                    "absolute reasoning intensity must be between 0.0 and 1.0",
                ));
            }
            Ok(ConfiguredReasoningIntent::Absolute(value))
        }

        match Wire::deserialize(deserializer)? {
            Wire::Value(value) => absolute::<D::Error>(value),
            Wire::Text(value) => {
                if let Some((direction, amount)) = value.split_once(':') {
                    let amount = amount
                        .parse::<tau_proto::ReasoningIntensity>()
                        .map_err(D::Error::custom)?;
                    if amount.millionths() <= 0 {
                        return Err(D::Error::custom(
                            "relative reasoning intensity magnitude must be positive",
                        ));
                    }
                    let signed = match direction {
                        "increase" => amount.millionths(),
                        "decrease" => amount.millionths().saturating_neg(),
                        _ => {
                            return Err(D::Error::custom(
                                "relative reasoning intensity must use increase:<decimal> or decrease:<decimal>",
                            ));
                        }
                    };
                    let delta =
                        tau_proto::ReasoningIntensityDelta::new(signed).ok_or_else(|| {
                            D::Error::custom("reasoning intensity delta must be nonzero")
                        })?;
                    Ok(Self::Relative(delta))
                } else {
                    value
                        .parse::<tau_proto::ReasoningIntent>()
                        .map_err(D::Error::custom)
                        .and_then(absolute::<D::Error>)
                }
            }
        }
    }
}

impl ConfiguredReasoningIntent {
    /// Resolves this setting against inherited portable intent.
    fn resolve(self, inherited: tau_proto::ReasoningIntent) -> tau_proto::ReasoningIntent {
        match self {
            Self::Absolute(value) => value,
            Self::Relative(delta) => inherited.adjust(delta),
        }
    }
}

impl<'de, T> Deserialize<'de> for ConfiguredRoleSetting<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire<T> {
            Absolute(T),
            Relative(String),
        }

        match Wire::deserialize(deserializer)? {
            Wire::Absolute(value) => Ok(Self::Absolute(value)),
            Wire::Relative(value) => {
                let (direction, amount) = value
                    .split_once(':')
                    .map_or((value.as_str(), 1), |(direction, amount)| {
                        (direction, amount.parse::<u8>().unwrap_or(0))
                    });
                if amount == 0 {
                    return Err(D::Error::custom(
                        "relative role setting amount must be a positive integer",
                    ));
                }
                match direction {
                    "increase" => NonZeroU8::new(amount)
                        .map(tau_proto::UiRoleSettingAdjustment::Increase)
                        .map(Self::Relative)
                        .ok_or_else(|| {
                            D::Error::custom(
                                "relative role setting amount must be a positive integer",
                            )
                        }),
                    "decrease" => NonZeroU8::new(amount)
                        .map(tau_proto::UiRoleSettingAdjustment::Decrease)
                        .map(Self::Relative)
                        .ok_or_else(|| {
                            D::Error::custom(
                                "relative role setting amount must be a positive integer",
                            )
                        }),
                    _ => Err(D::Error::custom(
                        "relative role setting must be increase, decrease, increase:<amount>, or decrease:<amount>",
                    )),
                }
            }
        }
    }
}

trait RelativeRoleSettingValue: Copy {
    /// Applies Tau's shared, saturating positive adjustment.
    fn adjust(self, adjustment: tau_proto::UiRoleSettingAdjustment) -> Self;
}

impl RelativeRoleSettingValue for tau_proto::Verbosity {
    fn adjust(self, adjustment: tau_proto::UiRoleSettingAdjustment) -> Self {
        tau_proto::Verbosity::adjust(self, adjustment)
    }
}

impl RelativeRoleSettingValue for tau_proto::ThinkingSummary {
    fn adjust(self, adjustment: tau_proto::UiRoleSettingAdjustment) -> Self {
        tau_proto::ThinkingSummary::adjust(self, adjustment)
    }
}

impl<T: RelativeRoleSettingValue> ConfiguredRoleSetting<T> {
    /// Resolves this setting against an absolute inherited value.
    fn resolve(self, inherited: T) -> T {
        match self {
            Self::Absolute(value) => value,
            Self::Relative(adjustment) => inherited.adjust(adjustment),
        }
    }
}

pub(super) fn present_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn agent_enable_default() -> Option<Option<bool>> {
    Some(Some(true))
}

fn agent_visible_default() -> Option<Option<bool>> {
    Some(Some(true))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AgentRolePatch {
    /// Role-only designation; never inherited from agent or group defaults.
    #[serde(deserialize_with = "present_option")]
    main_priority: Option<Option<u64>>,
    #[serde(deserialize_with = "present_option")]
    enable: Option<Option<bool>>,
    #[serde(deserialize_with = "present_option")]
    visible: Option<Option<bool>>,
    #[serde(deserialize_with = "present_option")]
    order: Option<Option<i64>>,
    #[serde(deserialize_with = "present_option")]
    description: Option<Option<String>>,
    #[serde(deserialize_with = "present_option")]
    model: Option<Option<ModelId>>,
    #[serde(deserialize_with = "present_option")]
    effort: Option<Option<ConfiguredReasoningIntent>>,
    #[serde(deserialize_with = "present_option")]
    verbosity: Option<Option<ConfiguredRoleSetting<tau_proto::Verbosity>>>,
    #[serde(deserialize_with = "present_option")]
    thinking_summary: Option<Option<ConfiguredRoleSetting<tau_proto::ThinkingSummary>>>,
    #[serde(deserialize_with = "present_option")]
    service_tier: Option<Option<tau_proto::ServiceTier>>,
    #[serde(deserialize_with = "present_option")]
    inference_compaction: Option<Option<RoleCompaction>>,
    compactions: BTreeMap<String, CompactionPolicyPatch>,
    /// Role-specific alert patches applied after group defaults.
    context_size_alerts: BTreeMap<String, ContextSizeAlertPatch>,

    prompt_fragments: Option<Vec<RolePromptFragment>>,
    #[serde(deserialize_with = "present_option")]
    prompt_override: Option<Option<String>>,
    #[serde(deserialize_with = "present_option")]
    tools: Option<Option<Vec<ToolName>>>,

    disable_tool_tags: Option<Vec<ToolTagPattern>>,

    enable_tool_tags: Option<Vec<ToolTagPattern>>,

    disable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,

    enable_tool_groups: Option<Vec<tau_proto::ToolGroupName>>,

    disable_tools: Option<Vec<ToolName>>,

    enable_tools: Option<Vec<ToolName>>,

    required_skills: Option<Vec<tau_proto::SkillName>>,
    /// Exact model-visible tools required before this role can start.
    required_tools: Option<Vec<ToolName>>,
    /// Logical web capability policy patch.
    web_tools: Option<RawWebToolsPolicy>,
}

impl RawRoleGroup {
    fn defaults(&self) -> AgentRolePatch {
        AgentRolePatch {
            main_priority: None,
            enable: self.enable,
            visible: self.visible,
            order: self.order,
            description: self.description.clone(),
            model: self.model.clone(),
            effort: self.effort,
            verbosity: self.verbosity,
            thinking_summary: self.thinking_summary,
            service_tier: self.service_tier,
            inference_compaction: self.inference_compaction,
            compactions: self.compactions.clone(),
            context_size_alerts: self.context_size_alerts.clone(),
            prompt_fragments: self.prompt_fragments.clone(),
            prompt_override: self.prompt_override.clone(),
            tools: self.tools.clone(),
            disable_tool_tags: self.disable_tool_tags.clone(),
            enable_tool_tags: self.enable_tool_tags.clone(),
            disable_tool_groups: self.disable_tool_groups.clone(),
            enable_tool_groups: self.enable_tool_groups.clone(),
            disable_tools: self.disable_tools.clone(),
            enable_tools: self.enable_tools.clone(),
            required_skills: self.required_skills.clone(),
            required_tools: self.required_tools.clone(),
            web_tools: self.web_tools.clone(),
        }
    }
}

/// One command-line role availability override, applied after all config files.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub enum RoleCliOverride {
    /// Enable a named role in the effective role set.
    Enable(String),
    /// Disable a named role in the effective role set.
    Disable(String),
    /// Disable all roles before later command-line role overrides are applied.
    DisableAll,
}

/// One command-line extension availability override, applied after all config
/// files and built-in extension defaults are merged.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub enum ExtensionCliOverride {
    /// Enable a named extension in the effective extension set.
    Enable(String),
    /// Disable a named extension in the effective extension set.
    Disable(String),
    /// Enable all configured extensions before later command-line extension
    /// overrides are applied.
    EnableAll,
    /// Disable all configured extensions before later command-line extension
    /// overrides are applied.
    DisableAll,
}

impl HarnessSettings {
    /// The fully-populated baseline that ships with tau, parsed from
    /// the embedded `built-in.harness.yaml`.
    pub fn built_in() -> Self {
        let mut s: Self = parse_built_in_yaml("built-in.harness.yaml", BUILT_IN_HARNESS_YAML);
        s.remove_disabled_roles();
        s.apply_agent_globals_to_roles();
        s
    }

    /// Returns the validated inclusive policy for activating-input `wait`
    /// calls.
    #[must_use]
    pub const fn wait_timeout_bounds(&self) -> WaitTimeoutBounds {
        self.agent_timing.wait_timeout_bounds
    }

    fn apply_role_group_overrides(
        &mut self,
        groups: RawRoleGroups,
        agent_defaults: &AgentRole,
    ) -> Result<(), SettingsError> {
        self.apply_role_group_members(&groups, agent_defaults)?;
        self.apply_role_group_defaults(&groups);
        self.apply_role_overrides(&groups);
        Ok(())
    }

    /// Registers role-group membership without applying group or role patches.
    ///
    /// The layered loader first gathers all members, so defaults from an
    /// earlier source also apply to roles introduced by a later source.
    fn apply_role_group_members(
        &mut self,
        groups: &RawRoleGroups,
        agent_defaults: &AgentRole,
    ) -> Result<(), SettingsError> {
        for (group_name, group) in groups {
            let group_exists = self
                .role_groups
                .iter()
                .any(|existing_group| existing_group.name == group_name.as_str());
            if group.roles.is_empty() {
                if !group_exists {
                    self.role_groups.push(RoleGroup {
                        name: group_name.clone(),
                        roles: Vec::new(),
                    });
                }
                continue;
            }
            for role_name in group.roles.keys() {
                let override_role = AgentRole {
                    context_size_alerts: self.context_size_alerts.clone(),
                    ..agent_defaults.clone()
                };
                self.ensure_role_group_member(group_name, role_name)?;
                self.roles.entry(role_name.clone()).or_insert(override_role);
            }
        }
        Ok(())
    }

    /// Applies each source's group defaults after every role has joined its
    /// group, and before any source's per-role overrides.
    fn apply_role_group_defaults(&mut self, groups: &RawRoleGroups) {
        for (group_name, group) in groups {
            let Some(role_names) = self
                .role_groups
                .iter()
                .find(|existing_group| existing_group.name == group_name.as_str())
                .map(|existing_group| existing_group.roles.clone())
            else {
                continue;
            };
            let group_defaults = group.defaults();
            for role_name in role_names {
                if let Some(role) = self.roles.get_mut(&role_name) {
                    role.apply_patch(&group_defaults);
                }
            }
        }
    }

    /// Applies every per-role patch in one source after all group defaults have
    /// established the inheritance base.
    fn apply_role_overrides(&mut self, groups: &RawRoleGroups) {
        for group in groups.values() {
            for (role_name, role_overrides) in &group.roles {
                if let Some(role) = self.roles.get_mut(role_name) {
                    role.apply_patch(role_overrides);
                }
            }
        }
    }

    fn apply_agent_defaults_to_roles(&mut self, defaults: &AgentRolePatch) {
        for role in self.roles.values_mut() {
            role.apply_patch(defaults);
        }
    }

    fn apply_role_cli_overrides(
        &mut self,
        overrides: &[RoleCliOverride],
    ) -> Result<(), SettingsError> {
        for override_ in overrides {
            match override_ {
                RoleCliOverride::Enable(role_name) => {
                    let role = self
                        .roles
                        .get_mut(role_name)
                        .ok_or_else(|| SettingsError::UnknownRoleCliOverride(role_name.clone()))?;
                    role.enable = Some(true);
                }
                RoleCliOverride::Disable(role_name) => {
                    let role = self
                        .roles
                        .get_mut(role_name)
                        .ok_or_else(|| SettingsError::UnknownRoleCliOverride(role_name.clone()))?;
                    role.enable = Some(false);
                }
                RoleCliOverride::DisableAll => {
                    for role in self.roles.values_mut() {
                        role.enable = Some(false);
                    }
                }
            }
        }
        Ok(())
    }

    fn remove_disabled_roles(&mut self) {
        self.roles
            .retain(|_role_name, role| role.enable.unwrap_or(true));
        for group in &mut self.role_groups {
            group
                .roles
                .retain(|role_name| self.roles.contains_key(role_name));
        }
        self.role_groups.retain(|group| !group.roles.is_empty());
    }

    fn ensure_role_group_member(
        &mut self,
        group_name: &str,
        role_name: &str,
    ) -> Result<(), SettingsError> {
        for group in &mut self.role_groups {
            if group.roles.iter().any(|existing| existing == role_name) {
                if group.name == group_name {
                    return Ok(());
                }
                return Err(SettingsError::DuplicateGroupedRole {
                    role: role_name.to_owned(),
                    first_group: group.name.clone(),
                    second_group: group_name.to_owned(),
                });
            }
        }

        if let Some(group) = self
            .role_groups
            .iter_mut()
            .find(|group| group.name == group_name)
        {
            group.roles.push(role_name.to_owned());
        } else {
            self.role_groups.push(RoleGroup {
                name: group_name.to_owned(),
                roles: vec![role_name.to_owned()],
            });
        }
        Ok(())
    }

    /// Returns the lowest-numbered effective main role, without selecting an
    /// instance. Effective settings validation rejects a tied minimum.
    #[must_use]
    pub fn main_role(&self) -> Option<&str> {
        self.roles
            .iter()
            .filter_map(|(name, role)| role.main_priority.map(|priority| (name, priority)))
            .min_by_key(|(_, priority)| *priority)
            .map(|(name, _)| name.as_str())
    }

    fn validate_main_role(&self) -> Result<(), SettingsError> {
        let Some(lowest) = self
            .roles
            .values()
            .filter_map(|role| role.main_priority)
            .min()
        else {
            return Ok(());
        };
        let mut main_roles = self
            .roles
            .iter()
            .filter_map(|(name, role)| {
                (role.main_priority == Some(lowest)).then_some(name.as_str())
            })
            .collect::<Vec<_>>();
        if main_roles.len() > 1 {
            main_roles.sort_unstable();
            return Err(SettingsError::Config(config::ConfigError::Message(
                format!(
                    "lowest `main_priority` {lowest} is tied between effective roles: {}",
                    main_roles.join(", ")
                ),
            )));
        }
        Ok(())
    }

    fn validate_context_size_alerts(&self) -> Result<(), SettingsError> {
        for (role_name, role) in &self.roles {
            for (alert_name, alert) in &role.context_size_alerts {
                if !alert.threshold.is_valid() {
                    return Err(SettingsError::Config(config::ConfigError::Message(
                        format!(
                            "role `{role_name}` context-size alert `{alert_name}` requires a positive threshold"
                        ),
                    )));
                }
                if alert.message.is_empty() {
                    return Err(SettingsError::Config(config::ConfigError::Message(
                        format!(
                            "role `{role_name}` context-size alert `{alert_name}` message must not be empty"
                        ),
                    )));
                }
                if !matches!(
                    alert.when.at,
                    ContextPolicyPoint::AfterResponse | ContextPolicyPoint::OuterTurnFinished
                ) || alert.when.idle.is_some()
                {
                    return Err(SettingsError::Config(config::ConfigError::Message(
                        format!(
                            "role `{role_name}` context-size alert `{alert_name}` only supports after_response or outer_turn_finished without idle"
                        ),
                    )));
                }
            }
            for (policy_name, policy) in &role.compactions {
                if matches!(policy.threshold, CompactionPolicyThreshold::Tokens(0)) {
                    return Err(SettingsError::Config(config::ConfigError::Message(
                        format!(
                            "role `{role_name}` compaction policy `{policy_name}` requires a threshold"
                        ),
                    )));
                }
                if let Err(error) = policy.when.validate_idle() {
                    return Err(SettingsError::Config(config::ConfigError::Message(
                        format!("role `{role_name}` compaction policy `{policy_name}` {error}"),
                    )));
                }
                if !matches!(
                    policy.when.at,
                    ContextPolicyPoint::Idle
                        | ContextPolicyPoint::BeforeInference
                        | ContextPolicyPoint::OuterTurnStarting
                        | ContextPolicyPoint::OuterTurnFinished
                ) {
                    return Err(SettingsError::Config(config::ConfigError::Message(
                        format!(
                            "role `{role_name}` compaction policy `{policy_name}` only supports before_inference, outer_turn_starting, outer_turn_finished or idle"
                        ),
                    )));
                }
            }
        }
        // The global map is independently public effective state. Validate it
        // after roles to retain established role-specific diagnostic priority.
        for (alert_name, alert) in &self.context_size_alerts {
            if !alert.threshold.is_valid() {
                return Err(SettingsError::Config(config::ConfigError::Message(
                    format!(
                        "agent-global context-size alert `{alert_name}` requires a positive threshold"
                    ),
                )));
            }
        }
        Ok(())
    }

    /// Validate every effective role's logical web policy after inheritance.
    fn validate_web_tools(&mut self) -> Result<(), SettingsError> {
        for (role_name, role) in &mut self.roles {
            role.web_tools
                .finalize(&format!("agents.roles.{role_name}.web_tools"))
                .map_err(|message| SettingsError::Config(config::ConfigError::Message(message)))?;
        }
        Ok(())
    }

    fn apply_prompt_fragment_overrides(&mut self, fragments: Vec<RolePromptFragment>) {
        for prompt_fragment in fragments {
            if !self.prompt_fragments.contains(&prompt_fragment) {
                self.prompt_fragments.push(prompt_fragment);
            }
        }
    }

    fn apply_required_skill_overrides(&mut self, skills: Vec<tau_proto::SkillName>) {
        for skill in skills {
            if !self.required_skills.contains(&skill) {
                self.required_skills.push(skill);
            }
        }
    }

    fn apply_context_size_alert_overrides(
        &mut self,
        alerts: BTreeMap<String, ContextSizeAlertPatch>,
    ) {
        apply_context_size_alert_patches(&mut self.context_size_alerts, &alerts);
        for role in self.roles.values_mut() {
            apply_context_size_alert_patches(&mut role.context_size_alerts, &alerts);
        }
    }

    fn apply_global_prompt_fragments_to_roles(&mut self) {
        for role in self.roles.values_mut() {
            for prompt_fragment in &self.prompt_fragments {
                if !role.prompt_fragments.contains(prompt_fragment) {
                    role.prompt_fragments.push(prompt_fragment.clone());
                }
            }
        }
    }

    fn apply_global_required_skills_to_roles(&mut self) {
        for role in self.roles.values_mut() {
            for skill in &self.required_skills {
                if !role.required_skills.contains(skill) {
                    role.required_skills.push(skill.clone());
                }
            }
        }
    }

    fn apply_agent_globals_to_roles(&mut self) {
        self.apply_global_prompt_fragments_to_roles();
        self.apply_global_required_skills_to_roles();
        for role in self.roles.values_mut() {
            for (name, alert) in &self.context_size_alerts {
                role.context_size_alerts
                    .entry(name.clone())
                    .or_insert_with(|| alert.clone());
            }
        }
    }

    /// Returns the configured session retention duration.
    #[must_use]
    pub fn session_retention(&self) -> Option<Duration> {
        self.session_retention.map(RetentionDuration::duration)
    }

    /// Returns the optional runtime inactivity limit for the current session.
    #[must_use]
    pub fn session_idle_shutdown(&self) -> Option<Duration> {
        self.session_idle_shutdown.map(RetentionDuration::duration)
    }

    /// Returns the idle grace period for completed delegates.
    #[must_use]
    pub fn agent_idle_unload(&self) -> Option<Duration> {
        self.agent_idle_unload.map(RetentionDuration::duration)
    }

    /// Returns the configured unreferenced-agent retention duration.
    #[must_use]
    pub fn agent_retention(&self) -> Option<Duration> {
        self.agent_retention.map(RetentionDuration::duration)
    }

    /// Returns the configured non-authoritative diagnostic retention duration.
    #[must_use]
    pub fn diagnostic_retention(&self) -> Option<Duration> {
        self.diagnostic_retention.map(RetentionDuration::duration)
    }

    /// Returns opportunistic original-byte cleanup age, independent of
    /// sessions.
    #[must_use]
    pub fn blob_retention(&self) -> Option<Duration> {
        self.blob_retention.map(RetentionDuration::duration)
    }
}

/// Stable identity for a Tau-owned component command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuiltinComponentIdentity {
    /// Tau's built-in provider component.
    Provider,
}

impl BuiltinComponentIdentity {
    /// Resolve identity from suffix tokens only after the caller has
    /// established that the command slot is Tau-owned or inherited as the
    /// current Tau executable. Arbitrary explicit commands must not call
    /// this to claim component authority.
    #[must_use]
    pub fn from_tau_owned_suffix(suffix: &[String]) -> Option<Self> {
        (suffix == ["component", "ext-provider-builtin"]).then_some(Self::Provider)
    }
}

/// One entry in the harness's `extensions` map.
///
/// All fields are optional on the wire so users can override just the
/// fields they care about for built-in extensions; the harness merges
/// these with built-in defaults at startup. `None` on any field means
/// "the user did not say anything" — distinct from an empty value the
/// user set on purpose.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtensionEntry {
    /// argv prefix prepended before `command`. Useful for wrappers
    /// that don't change the inner command, e.g.
    /// `["ssh", "user@host"]` to run remotely or
    /// `["bwrap", "--ro-bind", "/", "/", "--"]` to sandbox.
    pub prefix: Option<Vec<String>>,
    /// Optional instance-specific Tau-state presentation.
    pub tau_state_access: Option<TauStateAccess>,
    /// Optional ambient Tau runtime socket view for discovery and connection.
    pub tau_runtime_socket_access: Option<TauRuntimeSocketAccess>,

    /// Optional immutable prefix for this instance's structural tool names.
    ///
    /// The outer option preserves layering presence: an absent value inherits,
    /// explicit `null` clears, and a string sets the prefix.
    #[serde(default, deserialize_with = "present_option")]
    pub tool_prefix: Option<Option<tau_proto::ToolNamePrefix>>,

    /// argv of the extension itself. `command[0]` is the executable;
    /// the rest are arguments. For built-in extensions this defaults
    /// to `[<current-exe>]`. A new entry may provide a nonempty command
    /// explicitly, or omit `command` and provide a nonempty `suffix` to run
    /// that suffix as a subcommand of the current Tau executable. An explicit
    /// empty command is invalid and does not enable piggybacking.
    pub command: Option<Vec<String>>,

    /// Current working directory used when starting the extension process.
    ///
    /// The outer option tracks layered config presence: `None` means this layer
    /// did not mention `cwd`. `Some(Some(path))` sets or overrides the working
    /// directory, while `Some(None)` comes from explicit `cwd: null` and clears
    /// a lower-precedence cwd so the child inherits the harness process working
    /// directory.
    #[serde(default, deserialize_with = "present_option")]
    pub cwd: Option<Option<PathBuf>>,

    /// argv suffix appended after `command`. Symmetric to `prefix`.
    /// Built-in extensions use this to spell their subcommand (e.g.
    /// `["component", "ext-provider-builtin"]`) so the `command` slot stays
    /// as the tau binary path.
    pub suffix: Option<Vec<String>>,

    /// Whether to run this extension. Defaults to the built-in's
    /// `enable` (or `true` for user-added entries). Set to `false`
    /// to keep the entry in config but skip spawning.
    pub enable: Option<bool>,

    /// Whether harness startup requires this enabled extension to initialize.
    /// Defaults to the built-in's `require` value, or `true` for user-added
    /// entries and built-ins that do not specify it. Disabled extensions ignore
    /// this field because they are not desired at all.
    pub require: Option<bool>,

    /// Maximum number of seconds the harness waits for this extension to send
    /// its initial `Ready` after a successful supervised spawn.
    ///
    /// An absent value inherits the built-in value, or Tau's two-second general
    /// default for user-added extensions. Values must be within one through
    /// 3,600 seconds.
    pub startup_timeout_seconds: Option<u64>,

    /// Role tag. Built-in providers use `role: "provider"`; entries
    /// without that role are treated as tool extensions.
    pub role: Option<String>,

    /// Free-form configuration object handed to the extension at
    /// startup via `LifecycleConfigure`. The harness does not
    /// interpret it — the extension defines and validates its own
    /// schema. Absent on the wire means "merge nothing in", so the
    /// built-in's default config object is used unchanged.
    pub config: Option<serde_json::Value>,

    /// Secret names this extension is allowed to receive, keyed by secret name.
    pub secrets: Option<BTreeMap<String, ExtensionSecretEntry>>,
}

/// Per-secret declaration for one extension.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtensionSecretEntry {
    /// Whether startup may continue when this secret is unavailable. Required
    /// by default.
    pub optional: bool,
}

/// One command-line harness config override in `key=value` form.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessConfigCliOverride {
    /// Dotted config path to override, e.g.
    /// `extensions.core-shell.config.working_directory`.
    pub key: String,
    /// Raw right-hand side parsed as YAML when applied.
    pub raw_value: String,
}

/// Public environment variable containing a JSON object of provider aliases.
pub const TAU_PROVIDER_ALIASES_ENV: &str = "TAU_PROVIDER_ALIASES";
/// Public environment variable containing a JSON object of model-name aliases.
pub const TAU_MODEL_ALIASES_ENV: &str = "TAU_MODEL_ALIASES";

/// One typed `--provider-alias FROM=TO` startup override.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderAliasCliOverride {
    /// Alias name used in configured model references.
    pub from: ProviderName,
    /// Provider name substituted at startup.
    pub to: ProviderName,
}

impl FromStr for ProviderAliasCliOverride {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (from, to) = parse_alias_assignment(value)?;
        Ok(Self {
            from: from
                .parse()
                .map_err(|error| format!("invalid provider alias name: {error}"))?,
            to: to
                .parse()
                .map_err(|error| format!("invalid provider alias target: {error}"))?,
        })
    }
}

/// One typed `--model-alias FROM=TO` startup override.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelAliasCliOverride {
    /// Exact model-name suffix used in configured model references.
    pub from: ModelName,
    /// Exact model-name suffix substituted at startup.
    pub to: ModelName,
}

impl FromStr for ModelAliasCliOverride {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (from, to) = parse_alias_assignment(value)?;
        Ok(Self {
            from: from
                .parse()
                .map_err(|error| format!("invalid model alias name: {error}"))?,
            to: to
                .parse()
                .map_err(|error| format!("invalid model alias target: {error}"))?,
        })
    }
}

/// Environment and dedicated CLI sources for startup-only model references.
#[derive(Default)]
pub struct ModelReferenceAliasSources<'a> {
    /// Public provider-alias JSON environment value.
    pub provider_environment: Option<OsString>,
    /// Public model-alias JSON environment value.
    pub model_environment: Option<OsString>,
    /// Ordered dedicated provider CLI operations.
    pub provider_cli: &'a [ProviderAliasCliOverride],
    /// Ordered dedicated model CLI operations.
    pub model_cli: &'a [ModelAliasCliOverride],
}

/// Splits a dedicated alias operation at its first equals sign without
/// trimming provider-meaningful or model-meaningful bytes.
fn parse_alias_assignment(value: &str) -> Result<(&str, &str), String> {
    let Some((from, to)) = value.split_once('=') else {
        return Err("expected FROM=TO".to_owned());
    };
    if from.is_empty() {
        return Err("alias name must not be empty".to_owned());
    }
    if to.is_empty() {
        return Err("alias target must not be empty".to_owned());
    }
    Ok((from, to))
}

/// Converts public environment alias maps and dedicated CLI operations into
/// final generic config layers. Environment maps apply first; repeated CLI
/// operations then replace matching keys in command-line order.
pub fn model_reference_alias_config_overrides(
    sources: ModelReferenceAliasSources<'_>,
) -> Result<Vec<HarnessConfigCliOverride>, SettingsError> {
    use crate::provider_aliases::ProviderAliasTargets;
    let mut providers = parse_alias_environment::<ProviderName, ProviderAliasTargets>(
        TAU_PROVIDER_ALIASES_ENV,
        sources.provider_environment,
    )?;
    let mut models = parse_alias_environment::<ModelName, ModelName>(
        TAU_MODEL_ALIASES_ENV,
        sources.model_environment,
    )?;
    for override_ in sources.provider_cli {
        providers.insert(
            override_.from.clone(),
            ProviderAliasTargets::Single(override_.to.clone()),
        );
    }
    for override_ in sources.model_cli {
        models.insert(override_.from.clone(), override_.to.clone());
    }
    let mut overrides = Vec::new();
    if !providers.is_empty() {
        overrides.push(HarnessConfigCliOverride {
            key: "aliases.providers".to_owned(),
            raw_value: serde_json::to_string(&providers)
                .expect("provider alias maps always serialize"),
        });
    }
    if !models.is_empty() {
        overrides.push(HarnessConfigCliOverride {
            key: "aliases.models".to_owned(),
            raw_value: serde_json::to_string(&models).expect("model alias maps always serialize"),
        });
    }
    Ok(overrides)
}

/// Parses one public alias environment variable as a strict JSON object.
fn parse_alias_environment<T, V>(
    variable: &'static str,
    value: Option<OsString>,
) -> Result<BTreeMap<T, V>, SettingsError>
where
    T: Ord + for<'de> Deserialize<'de>,
    V: for<'de> Deserialize<'de>,
{
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let value = value.into_string().map_err(|_| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "{variable} must contain valid UTF-8 JSON"
        )))
    })?;
    serde_json::from_str(&value).map_err(|error| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "{variable} must be a JSON object of alias names to targets: {error}"
        )))
    })
}

impl FromStr for HarnessConfigCliOverride {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some((key, raw_value)) = value.split_once('=') else {
            return Err("expected KEY=VALUE".to_owned());
        };
        if key.is_empty() {
            return Err("harness config override key must not be empty".to_owned());
        }
        Ok(Self {
            key: key.to_owned(),
            raw_value: raw_value.to_owned(),
        })
    }
}

// ---------------------------------------------------------------------------
// Harness roles
// ---------------------------------------------------------------------------

/// Partial harness role settings loaded from `harness.yaml` and persisted
/// to state. `None` means "use the selected model's fallback" for every field.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct AgentRole {
    /// Role priority for lazy creation of the optional session-owned main
    /// agent.
    ///
    /// Ordinary agents may use the same role without becoming main. This
    /// field is role-only: lowest enabled effective number wins, a tied
    /// minimum is an error, and zero is a valid candidate. None is not a
    /// candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_priority: Option<u64>,
    /// Whether this role is part of the effective runtime role set. Defaults to
    /// enabled; set to `false` in a higher-precedence config layer to hide a
    /// built-in or lower-layer role without deleting the rest of its settings.
    ///
    /// `enabled` was a mistaken old spelling. Keep it as a little bandaid for
    /// reading old config during migration.
    #[serde(alias = "enabled", skip_serializing_if = "Option::is_none")]
    pub enable: Option<bool>,
    /// Whether this role appears in the built-in delegate-role prompt catalog.
    ///
    /// Visibility only controls that catalog. It does not affect role
    /// availability, authorization, or explicit `agent_start` requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
    /// Optional role ordering key within a role group. Lower values come first;
    /// roles with the same order, or without an order, are sorted by role name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<i64>,
    /// Short free-form summary shown in role-selection completion menus.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Model id preferred by this role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Reasoning effort preferred by this role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<tau_proto::ReasoningIntent>,
    /// Output verbosity preferred by this role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<tau_proto::Verbosity>,
    /// Thinking-summary mode preferred by this role.
    #[serde(skip_serializing_if = "Option::is_none", alias = "thinkingSummary")]
    pub thinking_summary: Option<tau_proto::ThinkingSummary>,
    /// Provider service tier preferred by this role.
    #[serde(skip_serializing_if = "Option::is_none", alias = "serviceTier")]
    pub service_tier: Option<tau_proto::ServiceTier>,
    /// Singular provider-inline and reactive-overflow compaction policy.
    #[serde(skip_serializing_if = "Option::is_none", alias = "inferenceCompaction")]
    pub inference_compaction: Option<RoleCompaction>,
    /// Named harness-scheduled standalone compaction policies.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub compactions: BTreeMap<String, CompactionPolicy>,
    /// Named internal prompts injected after provider-reported context usage
    /// exceeds each enabled alert's token threshold.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        alias = "contextSizeAlerts"
    )]
    pub context_size_alerts: BTreeMap<String, ContextSizeAlert>,
    /// Prompt fragments contributed by this role. Fragments are rendered as
    /// Handlebars templates and ordered together with tool/extension fragments.
    #[serde(skip_serializing_if = "Vec::is_empty", alias = "promptFragments")]
    pub prompt_fragments: Vec<RolePromptFragment>,
    /// Optional system prompt template name for this role. "built-in" selects
    /// Tau's embedded default template. Other names resolve to
    /// `<config_dir>/prompts/<name>.hbs`.
    #[serde(skip_serializing_if = "Option::is_none", alias = "promptOverride")]
    pub prompt_override: Option<String>,
    /// Explicit internal tool names enabled for this role. When unset, tools
    /// use their own default enablement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolName>>,
    /// Logical web capability policy compiled at prompt materialization.
    #[serde(default, alias = "webTools")]
    pub web_tools: WebToolsPolicy,
    /// Tool tag patterns disabled after global policy and before role-level tag
    /// enables.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "disableToolTags"
    )]
    pub disable_tool_tags: Vec<ToolTagPattern>,
    /// Tool tag patterns enabled after role-level tag disables and global
    /// policy.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "enableToolTags"
    )]
    pub enable_tool_tags: Vec<ToolTagPattern>,
    /// Tool group names disabled after tag changes and before group enables.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "disableToolGroups"
    )]
    pub disable_tool_groups: Vec<tau_proto::ToolGroupName>,
    /// Tool group names enabled after group disables and before individual tool
    /// changes.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "enableToolGroups"
    )]
    pub enable_tool_groups: Vec<tau_proto::ToolGroupName>,
    /// Internal tool names disabled before final individual tool enables.
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "disableTools")]
    pub disable_tools: Vec<ToolName>,
    /// Internal tool names enabled last for this role.
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "enableTools")]
    pub enable_tools: Vec<ToolName>,
    /// Exact skill names that must be model-loadable before this role is
    /// available. Agent-global, group, and role requirements are additive and
    /// de-duplicated.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "requiredSkills"
    )]
    pub required_skills: Vec<tau_proto::SkillName>,
    /// Exact model-visible registered tool names that must be effective before
    /// startup or creation of an agent in this role. Group and role
    /// requirements accumulate across layers; an empty list adds no
    /// requirements.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_tools: Vec<ToolName>,
}

/// Automatic provider-side compaction policy for a harness role.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoleCompaction {
    /// Ask the provider to use its model-specific default threshold.
    ProviderDefault,
    /// Do not request provider-side automatic compaction.
    Disabled,
    /// Ask the provider to compact at an explicit token threshold.
    Threshold(u64),
    /// Ask the provider to compact when this many tokens remain in the selected
    /// model's context window.
    Reserve(u64),
}

impl Serialize for RoleCompaction {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        match self {
            Self::ProviderDefault => serializer.serialize_str("provider_default"),
            Self::Disabled => serializer.serialize_str("disabled"),
            Self::Threshold(tokens) | Self::Reserve(tokens) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(
                    if matches!(self, Self::Threshold(_)) {
                        "threshold"
                    } else {
                        "reserve"
                    },
                    tokens,
                )?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for RoleCompaction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Name(String),
            Boundary(Boundary),
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Boundary {
            threshold: Option<u64>,
            reserve: Option<u64>,
        }

        match Wire::deserialize(deserializer)? {
            Wire::Name(name) if name == "provider_default" => Ok(Self::ProviderDefault),
            Wire::Name(name) if name == "disabled" => Ok(Self::Disabled),
            Wire::Name(name) => Err(D::Error::custom(format!(
                "unknown compaction policy `{name}`"
            ))),
            Wire::Boundary(Boundary { threshold, reserve }) => match (threshold, reserve) {
                (Some(_), Some(_)) => Err(D::Error::custom(
                    "compaction policy cannot set both `threshold` and `reserve`",
                )),
                (Some(tokens), None) => Ok(Self::Threshold(tokens)),
                (None, Some(tokens)) => Ok(Self::Reserve(tokens)),
                (None, None) => Err(D::Error::custom(
                    "compaction policy requires `threshold` or `reserve`",
                )),
            },
        }
    }
}

/// Lifecycle point at which a context policy is evaluated.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextPolicyPoint {
    /// Immediately after a successful ordinary provider response.
    AfterResponse,
    /// At the existing safe checkpoint immediately before ordinary inference.
    #[default]
    BeforeInference,
    /// Before the first ordinary inference of newly admitted outer-turn work.
    OuterTurnStarting,
    /// After the durable outer-turn finish has committed.
    OuterTurnFinished,
    /// After a continuous idle period following a committed outer-turn finish.
    Idle,
}

/// Shared lifecycle and logical-status selector for context policies.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "ContextPolicyWhenPatch")]
pub struct ContextPolicyWhen {
    /// Lifecycle point at which this policy is evaluated.
    pub at: ContextPolicyPoint,
    /// Positive delay required only for idle compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<CompactionIdle>,
    /// Logical work phases accepted by the policy; `None` accepts every phase.
    pub statuses: Option<Vec<tau_proto::AgentWorkStatusPhase>>,
}

impl Default for ContextPolicyWhen {
    fn default() -> Self {
        Self {
            idle: None,
            at: ContextPolicyPoint::BeforeInference,
            statuses: None,
        }
    }
}

impl ContextPolicyWhen {
    /// Check only the effective condition: partial patches may inherit either
    /// field.
    fn validate_idle(&self) -> Result<(), &'static str> {
        if (self.at == ContextPolicyPoint::Idle) != self.idle.is_some() {
            return Err("requires `when.idle` exactly when `when.at` is idle");
        }
        Ok(())
    }
}

impl TryFrom<ContextPolicyWhenPatch> for ContextPolicyWhen {
    type Error = &'static str;

    fn try_from(patch: ContextPolicyWhenPatch) -> Result<Self, Self::Error> {
        let mut when = Self::default();
        patch.apply_to(&mut when, Self::default());
        when.validate_idle()?;
        Ok(when)
    }
}

/// Threshold used by one harness-scheduled standalone compaction policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompactionPolicyThreshold {
    /// Resolve the provider-published standalone threshold for the selected
    /// model.
    ProviderDefault,
    /// Compact at this explicit positive token count.
    Tokens(u64),
    /// Compact when this many tokens remain in the selected model's context
    /// window.
    Reserve(u64),
}

/// Error returned when a remaining-context reserve cannot fit the selected
/// model's context window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompactionReserveError {
    /// Context window published for the selected model.
    pub context_window: u64,
    /// Configured number of tokens to keep in reserve.
    pub reserve: u64,
}

impl fmt::Display for CompactionReserveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "compaction reserve {} exceeds selected model context window {}",
            self.reserve, self.context_window
        )
    }
}

impl std::error::Error for CompactionReserveError {}

/// Converts a remaining-context reserve into the equivalent used-context
/// threshold for the selected model.
pub fn compaction_threshold_from_reserve(
    context_window: u64,
    reserve: u64,
) -> Result<u64, CompactionReserveError> {
    context_window
        .checked_sub(reserve)
        .ok_or(CompactionReserveError {
            context_window,
            reserve,
        })
}

impl Serialize for CompactionPolicyThreshold {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::ProviderDefault => serializer.serialize_str("provider_default"),
            Self::Tokens(tokens) => serializer.serialize_u64(*tokens),
            Self::Reserve(tokens) => {
                use serde::ser::SerializeMap;

                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("reserve", tokens)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for CompactionPolicyThreshold {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Scalar(CompactionPolicyThresholdScalarWire),
            Reserve(CompactionReserveWire),
        }
        match Wire::deserialize(deserializer)? {
            Wire::Scalar(wire) => wire.into_threshold::<D::Error>(),
            Wire::Reserve(CompactionReserveWire { reserve }) => Ok(Self::Reserve(reserve)),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CompactionPolicyThresholdScalarWire {
    Tokens(u64),
    Name(String),
}

impl CompactionPolicyThresholdScalarWire {
    fn into_threshold<E>(self) -> Result<CompactionPolicyThreshold, E>
    where
        E: serde::de::Error,
    {
        match self {
            Self::Tokens(0) => Err(E::custom("compaction policy threshold must be positive")),
            Self::Tokens(tokens) => Ok(CompactionPolicyThreshold::Tokens(tokens)),
            Self::Name(name)
                if matches!(name.as_str(), "context_limit_safe" | "provider_default") =>
            {
                Ok(CompactionPolicyThreshold::ProviderDefault)
            }
            Self::Name(name) => Err(E::custom(format!(
                "unknown compaction policy threshold `{name}`"
            ))),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactionReserveWire {
    reserve: u64,
}

fn deserialize_optional_compaction_policy_threshold<'de, D>(
    deserializer: D,
) -> Result<Option<CompactionPolicyThreshold>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<CompactionPolicyThresholdScalarWire>::deserialize(deserializer)?
        .map(CompactionPolicyThresholdScalarWire::into_threshold::<D::Error>)
        .transpose()
}

/// One effective named harness-scheduled standalone compaction policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactionPolicy {
    /// Token boundary for this policy. `Reserve` is serialized through the
    /// sibling `reserve` key rather than `threshold`.
    pub threshold: CompactionPolicyThreshold,
    /// Whether this policy participates in evaluation.
    pub enable: bool,
    /// Lifecycle and logical-status selector.
    pub when: ContextPolicyWhen,
}

impl Serialize for CompactionPolicy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(None)?;
        match self.threshold {
            CompactionPolicyThreshold::Reserve(tokens) => {
                map.serialize_entry("reserve", &tokens)?;
            }
            threshold => map.serialize_entry("threshold", &threshold)?,
        }
        map.serialize_entry("enable", &self.enable)?;
        map.serialize_entry("when", &self.when)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for CompactionPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(
                default,
                deserialize_with = "deserialize_optional_compaction_policy_threshold"
            )]
            threshold: Option<CompactionPolicyThreshold>,
            reserve: Option<u64>,
            #[serde(default = "context_size_alert_enabled_default")]
            enable: bool,
            #[serde(default)]
            when: ContextPolicyWhen,
        }

        let wire = Wire::deserialize(deserializer)?;
        let threshold = compaction_policy_boundary(wire.threshold, wire.reserve)
            .map_err(D::Error::custom)?
            .ok_or_else(|| D::Error::missing_field("threshold or reserve"))?;
        Ok(Self {
            threshold,
            enable: wire.enable,
            when: wire.when,
        })
    }
}

impl CompactionPolicy {
    /// Creates an incomplete merge value that must acquire a threshold before
    /// it can become effective configuration.
    fn merge_seed() -> Self {
        Self {
            threshold: CompactionPolicyThreshold::Tokens(0),
            enable: true,
            when: ContextPolicyWhen::default(),
        }
    }
}

/// Presence-aware patch for one named standalone compaction policy.
#[derive(Clone, Debug, Default)]
struct CompactionPolicyPatch {
    /// Replacement boundary when this layer specifies one.
    threshold: Option<CompactionPolicyThreshold>,
    /// Replacement enablement when this layer specifies one.
    enable: Option<bool>,
    /// Nested condition patch; null resets the complete condition.
    when: Option<Option<ContextPolicyWhenPatch>>,
}

impl<'de> Deserialize<'de> for CompactionPolicyPatch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Wire {
            #[serde(
                default,
                deserialize_with = "deserialize_optional_compaction_policy_threshold"
            )]
            threshold: Option<CompactionPolicyThreshold>,
            reserve: Option<u64>,
            enable: Option<bool>,
            #[serde(deserialize_with = "present_option")]
            when: Option<Option<ContextPolicyWhenPatch>>,
        }

        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            threshold: compaction_policy_boundary(wire.threshold, wire.reserve)
                .map_err(D::Error::custom)?,
            enable: wire.enable,
            when: wire.when,
        })
    }
}

fn compaction_policy_boundary(
    threshold: Option<CompactionPolicyThreshold>,
    reserve: Option<u64>,
) -> Result<Option<CompactionPolicyThreshold>, &'static str> {
    match (threshold, reserve) {
        (Some(_), Some(_)) => Err("compaction policy cannot set both `threshold` and `reserve`"),
        (Some(threshold), None) => Ok(Some(threshold)),
        (None, Some(reserve)) => Ok(Some(CompactionPolicyThreshold::Reserve(reserve))),
        (None, None) => Ok(None),
    }
}

impl CompactionPolicyPatch {
    /// Applies all fields present in this layer to an effective merge value.
    fn apply_to(&self, policy: &mut CompactionPolicy) {
        if let Some(threshold) = self.threshold {
            policy.threshold = threshold;
        }
        if let Some(enable) = self.enable {
            policy.enable = enable;
        }
        if let Some(when) = &self.when {
            match when {
                Some(patch) => patch.apply_to(&mut policy.when, ContextPolicyWhen::default()),
                None => policy.when = ContextPolicyWhen::default(),
            }
        }
    }
}

/// Presence-aware patch for a context-policy condition.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ContextPolicyWhenPatch {
    /// Replacement point; null restores the action-specific default point.
    #[serde(deserialize_with = "present_option")]
    at: Option<Option<ContextPolicyPoint>>,
    /// Null clears the inherited idle delay.
    #[serde(deserialize_with = "present_option")]
    idle: Option<Option<CompactionIdle>>,
    /// Replacement status matcher; null accepts every phase.
    #[serde(deserialize_with = "present_optional_nonempty_statuses")]
    statuses: Option<Option<Vec<tau_proto::AgentWorkStatusPhase>>>,
}

impl ContextPolicyWhenPatch {
    /// Applies fields from this patch, resolving reset values from `default`.
    fn apply_to(&self, when: &mut ContextPolicyWhen, default: ContextPolicyWhen) {
        if let Some(at) = self.at {
            when.at = at.unwrap_or(default.at);
        }
        if let Some(idle) = self.idle {
            when.idle = idle;
        }
        if let Some(statuses) = &self.statuses {
            when.statuses.clone_from(statuses);
        }
    }
}

fn present_optional_nonempty_statuses<'de, D>(
    deserializer: D,
) -> Result<Option<Option<Vec<tau_proto::AgentWorkStatusPhase>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let statuses = Option::<Vec<tau_proto::AgentWorkStatusPhase>>::deserialize(deserializer)?;
    if statuses.as_ref().is_some_and(Vec::is_empty) {
        return Err(D::Error::custom(
            "context policy statuses must be null or a nonempty list",
        ));
    }
    Ok(Some(statuses))
}

/// Positive provider-input-token policy threshold for a context-size alert.
///
/// Layer merging privately retains `None` for a missing or authored-zero
/// threshold. Final settings validation must reject that marker before any
/// effective alert reaches serialization or runtime policy evaluation. Delaying
/// rejection preserves the role-and-alert-specific diagnostics produced after
/// all config layers have been applied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextSizeAlertThreshold(Option<NonZeroU64>);

impl ContextSizeAlertThreshold {
    /// Creates a positive alert threshold.
    #[must_use]
    pub const fn new(tokens: u64) -> Option<Self> {
        match NonZeroU64::new(tokens) {
            Some(tokens) => Some(Self(Some(tokens))),
            None => None,
        }
    }

    /// Returns the positive threshold as a raw token count for config display.
    #[must_use]
    pub const fn get(self) -> u64 {
        match self.0 {
            Some(tokens) => tokens.get(),
            None => panic!("incomplete context-size alert escaped validation"),
        }
    }

    /// Returns whether provider-reported input usage strictly exceeds this
    /// policy.
    #[must_use]
    pub fn is_exceeded_by(self, input_tokens: tau_proto::TokenCount) -> bool {
        input_tokens.get() > self.get()
    }

    /// Creates the private invalid marker used only while merging raw patches.
    const fn merge_seed() -> Self {
        Self(None)
    }

    /// Returns whether layered configuration supplied a positive threshold.
    ///
    /// Every public effective alert map must check this before it can leave the
    /// settings loader.
    const fn is_valid(self) -> bool {
        self.0.is_some()
    }
}

impl Serialize for ContextSizeAlertThreshold {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_u64(self.get())
    }
}

impl<'de> Deserialize<'de> for ContextSizeAlertThreshold {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let threshold = u64::deserialize(deserializer)?;
        Self::new(threshold)
            .ok_or_else(|| D::Error::custom("context-size alert threshold must be positive"))
    }
}

/// Effective configuration for one named context-size alert.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSizeAlert {
    /// Provider-reported input-token count above which the alert fires.
    pub threshold: ContextSizeAlertThreshold,
    /// Whether this alert is active. Defaults to `true`.
    #[serde(default = "context_size_alert_enabled_default")]
    pub enable: bool,
    /// Prompt-fragment-compatible template for the internal prompt injected
    /// when the threshold is crossed.
    #[serde(
        default = "context_size_alert_message_default",
        deserialize_with = "deserialize_nonempty_context_size_alert_message"
    )]
    pub message: String,
    /// Lifecycle and logical-status selector.
    #[serde(default = "context_size_alert_when_default")]
    pub when: ContextPolicyWhen,
}

impl ContextSizeAlert {
    /// Creates an incomplete private merge seed. Effective configuration is
    /// validated before this value can leave the settings loader.
    fn merge_seed() -> Self {
        Self {
            threshold: ContextSizeAlertThreshold::merge_seed(),
            enable: true,
            message: context_size_alert_message_default(),
            when: context_size_alert_when_default(),
        }
    }
}

fn context_size_alert_when_default() -> ContextPolicyWhen {
    ContextPolicyWhen {
        idle: None,
        at: ContextPolicyPoint::AfterResponse,
        statuses: None,
    }
}

fn context_size_alert_enabled_default() -> bool {
    true
}

fn context_size_alert_message_default() -> String {
    DEFAULT_CONTEXT_SIZE_ALERT_MESSAGE.to_owned()
}

fn deserialize_nonempty_context_size_alert_message<'de, D>(
    deserializer: D,
) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let message = String::deserialize(deserializer)?;
    if message.is_empty() {
        return Err(D::Error::custom(
            "context-size alert message must not be empty",
        ));
    }
    Ok(message)
}

/// Partial field update for one named alert during layered config merging.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ContextSizeAlertPatch {
    /// Replacement threshold when the current layer specifies one.
    threshold: Option<u64>,
    /// Replacement enablement when the current layer specifies one.
    enable: Option<bool>,
    /// Replacement prompt-message template when the current layer specifies
    /// one.
    message: Option<String>,
    /// Nested condition patch; null resets this alert to after-response/any.
    #[serde(deserialize_with = "present_option")]
    when: Option<Option<ContextPolicyWhenPatch>>,
}

impl ContextSizeAlertPatch {
    /// Applies every field present in this layer to an alert merge value.
    fn apply_to(&self, alert: &mut ContextSizeAlert) {
        if let Some(threshold) = self.threshold {
            // Zero deliberately becomes the same private invalid marker as an
            // omitted threshold. Post-merge validation then reports the fully
            // resolved role/global path instead of a layer-local serde error.
            alert.threshold = ContextSizeAlertThreshold::new(threshold)
                .unwrap_or_else(ContextSizeAlertThreshold::merge_seed);
        }
        if let Some(enable) = self.enable {
            alert.enable = enable;
        }
        if let Some(message) = &self.message {
            alert.message.clone_from(message);
        }
        if let Some(when) = &self.when {
            match when {
                Some(patch) => patch.apply_to(&mut alert.when, context_size_alert_when_default()),
                None => alert.when = context_size_alert_when_default(),
            }
        }
    }
}

fn apply_compaction_policy_patches(
    policies: &mut BTreeMap<String, CompactionPolicy>,
    patches: &BTreeMap<String, CompactionPolicyPatch>,
) {
    for (name, patch) in patches {
        let policy = policies
            .entry(name.clone())
            .or_insert_with(CompactionPolicy::merge_seed);
        patch.apply_to(policy);
    }
}

fn apply_context_size_alert_patches(
    alerts: &mut BTreeMap<String, ContextSizeAlert>,
    patches: &BTreeMap<String, ContextSizeAlertPatch>,
) {
    for (name, patch) in patches {
        let alert = alerts
            .entry(name.clone())
            .or_insert_with(ContextSizeAlert::merge_seed);
        patch.apply_to(alert);
    }
}

impl AgentRole {
    fn apply_patch(&mut self, patch: &AgentRolePatch) {
        if let Some(main_priority) = patch.main_priority {
            self.main_priority = main_priority;
        }
        if let Some(enable) = patch.enable {
            self.enable = enable;
        }
        if let Some(visible) = patch.visible {
            self.visible = visible;
        }
        if let Some(order) = patch.order {
            self.order = order;
        }
        if let Some(description) = &patch.description {
            self.description = description.clone();
        }
        if let Some(model) = &patch.model {
            self.model = model.clone();
        }
        if let Some(effort) = patch.effort {
            self.effort = effort.map(|setting| {
                setting.resolve(
                    self.effort
                        .unwrap_or(tau_proto::ReasoningIntent::ProviderDefault),
                )
            });
        }
        if let Some(verbosity) = patch.verbosity {
            self.verbosity = verbosity.map(|setting| {
                setting.resolve(self.verbosity.unwrap_or(tau_proto::Verbosity::Medium))
            });
        }
        if let Some(thinking_summary) = patch.thinking_summary {
            self.thinking_summary = thinking_summary.map(|setting| {
                setting.resolve(
                    self.thinking_summary
                        .unwrap_or(tau_proto::ThinkingSummary::Auto),
                )
            });
        }
        if let Some(service_tier) = patch.service_tier {
            self.service_tier = service_tier;
        }
        if let Some(compaction) = patch.inference_compaction {
            self.inference_compaction = Some(compaction.unwrap_or(RoleCompaction::ProviderDefault));
        }
        apply_compaction_policy_patches(&mut self.compactions, &patch.compactions);
        apply_context_size_alert_patches(&mut self.context_size_alerts, &patch.context_size_alerts);
        if let Some(prompt_fragments) = &patch.prompt_fragments {
            for prompt_fragment in prompt_fragments {
                if !self.prompt_fragments.contains(prompt_fragment) {
                    self.prompt_fragments.push(prompt_fragment.clone());
                }
            }
        }
        if let Some(prompt_override) = &patch.prompt_override {
            self.prompt_override = prompt_override.clone();
        }
        if let Some(tools) = &patch.tools {
            self.tools = tools.clone();
        }
        apply_tool_selector_patch(&mut self.disable_tool_tags, &patch.disable_tool_tags);
        apply_tool_selector_patch(&mut self.enable_tool_tags, &patch.enable_tool_tags);
        apply_tool_selector_patch(&mut self.disable_tool_groups, &patch.disable_tool_groups);
        apply_tool_selector_patch(&mut self.enable_tool_groups, &patch.enable_tool_groups);
        apply_tool_selector_patch(&mut self.disable_tools, &patch.disable_tools);
        apply_tool_selector_patch(&mut self.enable_tools, &patch.enable_tools);
        if let Some(web_tools) = &patch.web_tools {
            self.web_tools.apply_patch(web_tools);
        }
        if let Some(required_skills) = &patch.required_skills {
            for skill in required_skills {
                if !self.required_skills.contains(skill) {
                    self.required_skills.push(skill.clone());
                }
            }
        }
        if let Some(required_tools) = &patch.required_tools {
            for tool in required_tools {
                if !self.required_tools.contains(tool) {
                    self.required_tools.push(tool.clone());
                }
            }
        }
    }
}

/// Merge one role tool-policy selector without changing other list semantics.
fn apply_tool_selector_patch<T: Clone + PartialEq>(effective: &mut Vec<T>, patch: &Option<Vec<T>>) {
    if let Some(patch) = patch {
        if patch.is_empty() {
            effective.clear();
        } else {
            for selector in patch {
                if !effective.contains(selector) {
                    effective.push(selector.clone());
                }
            }
        }
    }
}

/// One prompt fragment configured on a harness role.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RolePromptFragment {
    /// Stable fragment name, preferably namespaced by role or purpose.
    pub name: String,
    /// Placement in the stock template; omitted agent-config sections default
    /// to role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<tau_proto::PromptSection>,
    /// Priority within the section. Lower values render first.
    pub priority: PromptPriority,
    /// Handlebars template text rendered into the system prompt.
    pub text: PromptContent,
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// Errors from settings loading.
#[derive(Debug)]
pub enum SettingsError {
    /// Error reported by the layered `config` crate or serde conversion.
    Config(config::ConfigError),
    /// A role name appeared in more than one role group.
    DuplicateGroupedRole {
        /// Duplicated role name.
        role: String,
        /// First group that contained the role.
        first_group: String,
        /// Later group that attempted to contain the same role.
        second_group: String,
    },
    /// A command-line role override named a role absent from effective config.
    UnknownRoleCliOverride(String),
    /// The requested configuration profile is not present in effective files.
    UnknownProfile(ProfileName),
    /// A profile names an extension absent from base configuration and
    /// built-ins.
    UnknownProfileExtension {
        /// The selected profile containing the bad target.
        profile: ProfileName,
        /// The extension name that no base or built-in entry defines.
        extension: String,
    },
    /// A `--harness-config KEY=VALUE` override had invalid syntax, YAML, or
    /// conflicting legacy/canonical key spellings.
    InvalidHarnessConfigCliOverride(String),
    /// A startup-only provider alias graph contains a closed cycle.
    ProviderAliasCycle {
        /// Closed cycle path, with the first provider repeated at the end.
        path: Vec<ProviderName>,
    },
    /// A startup-only model alias graph contains a closed cycle.
    ModelAliasCycle {
        /// Closed cycle path, with the first model name repeated at the end.
        path: Vec<ModelName>,
    },
}
impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(source) => write!(f, "settings error: {source}"),
            Self::DuplicateGroupedRole {
                role,
                first_group,
                second_group,
            } => write!(
                f,
                "role `{role}` appears in multiple role_groups (`{first_group}` and `{second_group}`)"
            ),
            Self::UnknownRoleCliOverride(role) => {
                write!(f, "unknown role in CLI override: `{role}`")
            }
            Self::UnknownProfile(profile) => {
                write!(f, "unknown configuration profile: `{profile}`")
            }
            Self::UnknownProfileExtension { profile, extension } => write!(
                f,
                "configuration profile `{profile}` changes unknown extension `{extension}`"
            ),
            Self::InvalidHarnessConfigCliOverride(message) => {
                write!(f, "invalid harness config CLI override: {message}")
            }
            Self::ProviderAliasCycle { path } => write!(
                f,
                "provider alias cycle: {}",
                path.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" -> ")
            ),
            Self::ModelAliasCycle { path } => write!(
                f,
                "model alias cycle: {}",
                path.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" -> ")
            ),
        }
    }
}

impl std::error::Error for SettingsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(source) => Some(source),
            Self::DuplicateGroupedRole { .. }
            | Self::UnknownRoleCliOverride(_)
            | Self::UnknownProfile(_)
            | Self::UnknownProfileExtension { .. }
            | Self::InvalidHarnessConfigCliOverride(_)
            | Self::ProviderAliasCycle { .. }
            | Self::ModelAliasCycle { .. } => None,
        }
    }
}

/// Environment variable selecting an ordered harness configuration profile
/// stack.
pub const TAU_PROFILE_ENV: &str = "TAU_PROFILE";

/// One validated profile name inside an ordered configuration selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileName(String);

impl ProfileName {
    /// Parses a non-empty profile name so loader callers cannot silently bypass
    /// selection validation.
    pub fn parse(value: impl Into<String>) -> Result<Self, SettingsError> {
        let value = value.into();
        if value.is_empty() {
            return Err(SettingsError::Config(config::ConfigError::Message(
                "configuration profile must not be empty".to_owned(),
            )));
        }
        Ok(Self(value))
    }

    /// Returns the profile name as its configuration-map key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProfileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// An ordered, nonempty selection of named configuration profiles.
///
/// Each entry is applied after the preceding one. Selection syntax ignores
/// surrounding ASCII spaces and tabs, matching comma-separated extension
/// environment settings, but retains duplicate names and their order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileSelection {
    /// Nonempty profile names in their exact application order, including
    /// deliberate duplicates.
    profiles: Vec<ProfileName>,
}

impl ProfileSelection {
    /// Parses comma-separated nonempty profile names.
    ///
    /// It trims only ASCII spaces and tabs around every item. Empty segments
    /// and items containing only any Unicode whitespace are configuration
    /// errors.
    pub fn parse(value: impl Into<String>) -> Result<Self, SettingsError> {
        let value = value.into();
        let mut profiles = Vec::new();
        for (index, item) in value.split(',').enumerate() {
            let name = item.trim_matches([' ', '\t']);
            if name.is_empty() || name.chars().all(char::is_whitespace) {
                return Err(SettingsError::Config(config::ConfigError::Message(
                    format!(
                        "configuration profile item {} is empty; expected NAME[,NAME...]",
                        index + 1
                    ),
                )));
            }
            profiles.push(ProfileName::parse(name)?);
        }
        Ok(Self { profiles })
    }

    /// Returns the selected profile names in application order.
    #[must_use]
    pub fn names(&self) -> &[ProfileName] {
        &self.profiles
    }
}

impl TryFrom<ProfileName> for ProfileSelection {
    type Error = SettingsError;

    /// Converts one canonical profile name into a one-item selection.
    ///
    /// This rejects a name that list parsing would split or trim, so a
    /// selection constructed in-process has the same identity when it crosses
    /// the daemon's [`TAU_PROFILE_ENV`] transport.
    fn try_from(profile: ProfileName) -> Result<Self, Self::Error> {
        let profile_name = profile.to_string();
        let selection = Self::parse(profile_name.clone())?;
        if selection.names().len() != 1 || selection.names()[0].as_str() != profile_name {
            return Err(SettingsError::Config(config::ConfigError::Message(
                "configuration profile must be one canonical selection item".to_owned(),
            )));
        }
        Ok(selection)
    }
}

impl fmt::Display for ProfileSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, profile) in self.profiles.iter().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            profile.fmt(f)?;
        }
        Ok(())
    }
}

/// Resolves the profile selection from a CLI flag or [`TAU_PROFILE_ENV`].
///
/// An explicit CLI value wins over the environment, which both win over the
/// top-level `default_profile` from layered base configuration. Empty
/// selections fail so typoed shell expansions do not silently select no stack.
pub fn selected_profile(
    cli_profile: Option<&str>,
) -> Result<Option<ProfileSelection>, SettingsError> {
    selected_profile_in(&TauDirs::default(), cli_profile)
}

/// Resolves an ordered profile selection for one explicit directory layout.
///
/// This reads only base configuration while finding `default_profile`, so a
/// profile cannot influence which selection is applied.
pub fn selected_profile_in(
    dirs: &TauDirs,
    cli_profile: Option<&str>,
) -> Result<Option<ProfileSelection>, SettingsError> {
    selected_profile_in_from_sources(dirs, cli_profile, std::env::var_os(TAU_PROFILE_ENV))
}

/// Resolves an ordered profile selection from an explicit directory layout and
/// already-read command-line and environment sources.
pub fn selected_profile_in_from_sources(
    dirs: &TauDirs,
    cli_profile: Option<&str>,
    environment_profile: Option<OsString>,
) -> Result<Option<ProfileSelection>, SettingsError> {
    match selected_profile_from_sources(cli_profile, environment_profile)? {
        Some(profile) => Ok(Some(profile)),
        None => default_profile_in(dirs)
            .and_then(|profile| profile.map(ProfileSelection::try_from).transpose()),
    }
}

/// Resolves a profile from already-read CLI and environment sources.
fn selected_profile_from_sources(
    cli_profile: Option<&str>,
    environment_profile: Option<OsString>,
) -> Result<Option<ProfileSelection>, SettingsError> {
    let profile = match cli_profile {
        Some(profile) => Some(profile.to_owned()),
        None => environment_profile
            .map(|profile| {
                profile.into_string().map_err(|_| {
                    SettingsError::Config(config::ConfigError::Message(format!(
                        "{TAU_PROFILE_ENV} must contain valid UTF-8"
                    )))
                })
            })
            .transpose()?,
    };
    match profile {
        Some(profile) => ProfileSelection::parse(profile).map(Some),
        None => Ok(None),
    }
}

impl From<config::ConfigError> for SettingsError {
    fn from(source: config::ConfigError) -> Self {
        Self::Config(source)
    }
}

/// Returns the selected Tau config directory (default `~/.config/tau`).
#[must_use]
pub fn config_dir() -> Option<PathBuf> {
    Directory::Config
        .override_path()
        .or_else(|| dirs::config_dir().map(|dir| dir.join("tau")))
}

/// Returns the selected Tau state directory (default `~/.local/state/tau`).
#[must_use]
pub fn state_dir() -> Option<PathBuf> {
    Directory::State.override_path().or_else(standard_state_dir)
}

/// Return the platform state root before Tau-specific directory overrides.
#[must_use]
pub fn standard_state_dir() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|dir| dir.join("tau"))
}

/// Returns the per-session storage root inside `state_dir`. Each
/// session lives in its own directory at
/// `<state_dir>/sessions/<session_id>/`; grouping them under a
/// dedicated subdirectory keeps the state dir's top level reserved
/// for tau-wide scalar state such as `cli.json`.
#[must_use]
pub fn sessions_dir_of(state_dir: &Path) -> PathBuf {
    state_dir.join("sessions")
}

/// Returns the persistent state directory reserved for one extension.
///
/// The harness passes this path to the extension in
/// [`tau_proto::Configure::state_dir`]. Extension names come from the resolved
/// harness configuration, including user-authored `harness.yaml` keys, so only
/// conservative names are accepted before joining under `state/ext/`: names
/// must be safe as one path component and unambiguous in dotted harness config
/// override paths.
pub fn extension_state_dir_of(
    state_dir: &Path,
    extension_name: &str,
) -> Result<PathBuf, InvalidExtensionName> {
    validate_extension_name(extension_name)?;
    Ok(state_dir.join("ext").join(extension_name))
}

/// Returns the harness-mediated durable secret root reserved for one configured
/// extension instance.
///
/// The harness never sends this path to the extension. The configured instance
/// name is validated before it becomes one path component.
pub fn extension_secret_dir_of(
    state_dir: &Path,
    extension_name: &str,
) -> Result<PathBuf, InvalidExtensionName> {
    validate_extension_name(extension_name)?;
    Ok(state_dir.join("secrets").join("ext").join(extension_name))
}

/// Returns the default mutable provider settings root for one configured
/// extension instance.
pub fn extension_provider_settings_dir_of(
    state_dir: &Path,
    extension_name: &str,
) -> Result<PathBuf, InvalidExtensionName> {
    validate_extension_name(extension_name)?;
    Ok(state_dir.join("provider-state").join(extension_name))
}

/// Returns the read-only portable provider profile root for one configured
/// extension instance.
pub fn extension_provider_config_dir_of(
    config_dir: &Path,
    extension_name: &str,
) -> Result<PathBuf, InvalidExtensionName> {
    validate_extension_name(extension_name)?;
    Ok(config_dir.join("providers").join(extension_name))
}

/// Validates that an extension name is safe to use as a single path component
/// in harness-owned per-extension paths and as an unambiguous segment in
/// dotted harness config override paths. Valid names contain only ASCII
/// letters, digits, `_`, and `-`.
pub fn validate_extension_name(extension_name: &str) -> Result<(), InvalidExtensionName> {
    if extension_name.len() > tau_proto::EXTENSION_NAME_MAX_BYTES {
        return Err(InvalidExtensionName {
            name: extension_name.to_owned(),
            reason: "extension name must be at most 128 ASCII bytes",
        });
    }
    if tau_proto::ExtensionName::parse(extension_name.to_owned()).is_err() {
        return Err(InvalidExtensionName {
            name: extension_name.to_owned(),
            reason: "extension name must contain 1-128 ASCII letters, digits, '_' or '-'",
        });
    }
    Ok(())
}

/// Error returned when a configured extension name is unsafe as a state
/// directory path component or ambiguous in dotted config override paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidExtensionName {
    name: String,
    reason: &'static str,
}

impl fmt::Display for InvalidExtensionName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid extension name `{}` for harness path/config key segment: {}",
            self.name, self.reason
        )
    }
}

impl std::error::Error for InvalidExtensionName {}

/// Returns the default tau per-session storage root
/// (`~/.local/state/tau/sessions`).
#[must_use]
pub fn sessions_dir() -> Option<PathBuf> {
    state_dir().map(|d| sessions_dir_of(&d))
}

/// Overridable directory layout for tau. Use the defaults (`Self::default()`)
/// for normal user runs or construct explicit paths for tests and custom
/// installations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TauDirs {
    /// Where to look for `cli.yaml`, `harness.yaml`, etc.
    pub config_dir: Option<PathBuf>,
    /// Where to read/write runtime state like persisted role settings.
    pub state_dir: Option<PathBuf>,
}

impl Default for TauDirs {
    fn default() -> Self {
        Self {
            config_dir: config_dir(),
            state_dir: state_dir(),
        }
    }
}

/// Testing-only settings loaded from `testing.yaml`.
///
/// This file is intentionally separate from normal `harness.yaml` settings
/// because it controls whether local development helpers may copy provider
/// credentials into scratch environments used by E2E tests.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TestingSettings {
    /// Exact extension-instance and provider pairs that `tau dev tmux start`
    /// may copy into its scratch Tau state directory.
    #[serde(default)]
    pub testing_providers: Vec<TestingProvider>,
}

/// One exact provider registration allowed in a development scratch harness.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct TestingProvider {
    /// Stable configured provider-extension instance name.
    pub extension: tau_proto::ExtensionName,
    /// Provider namespace inside that instance.
    pub provider: ProviderName,
}

/// Loads CLI settings from `cli.yaml` with `cli.d/*.yaml` overrides.
pub fn load_cli_settings() -> Result<CliSettings, SettingsError> {
    load_cli_settings_in(&TauDirs::default())
}

/// Like [`load_cli_settings`] but reads from an explicit directory layout.
///
/// The embedded `built-in.cli.yaml` is layered underneath the user's
/// own `cli.yaml` (and any `cli.d/*.yaml` drop-ins), so the user
/// can write a partial file and unmentioned fields fall back to the
/// shipped defaults. The `completions` and `bind` maps are merged
/// per-key on top so customizing one prefix or chord does not remove
/// the built-ins.
pub fn load_cli_settings_in(dirs: &TauDirs) -> Result<CliSettings, SettingsError> {
    let mut settings: CliSettings =
        load_yaml_layered_with_builtin(BUILT_IN_CLI_YAML, dirs.config_dir.as_deref(), "cli")?;
    let mut completions = CliSettings::built_in().completions;
    completions.extend(settings.completions);
    settings.completions = completions;
    let mut bindings = default_cli_bindings();
    bindings.extend(settings.bind);
    settings.bind = bindings;
    Ok(settings)
}

/// Loads optional testing settings from `testing.yaml`.
///
/// Missing files return `Ok(None)` so callers can keep safe defaults while
/// warning users that provider access has not been explicitly configured.
///
/// # Errors
///
/// Returns an error when `testing.yaml` exists but cannot be read, is not a
/// regular file, or does not parse as valid testing settings.
pub fn load_testing_settings(dirs: &TauDirs) -> Result<Option<TestingSettings>, SettingsError> {
    let Some(dir) = dirs.config_dir.as_deref() else {
        return Ok(None);
    };
    let path = dir.join("testing.yaml");
    let Some(metadata) = std::fs::metadata(&path).map(Some).or_else(|err| {
        if err.kind() == path_std_io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(SettingsError::Config(config::ConfigError::Message(
                format!("failed to inspect {}: {err}", path.display()),
            )))
        }
    })?
    else {
        return Ok(None);
    };
    if !metadata.is_file() {
        return Err(SettingsError::Config(config::ConfigError::Message(
            format!("{} exists but is not a regular file", path.display()),
        )));
    }
    let settings = config::Config::builder()
        .add_source(config::File::from(path).required(true))
        .build()?
        .try_deserialize::<TestingSettings>()?;
    Ok(Some(settings))
}

/// Loads the selected harness file, or discovers `harness.yaml`, drop-ins,
/// and a configured fallback profile under the selected config root.
pub fn load_harness_settings() -> Result<HarnessSettings, SettingsError> {
    let dirs = TauDirs::default();
    match crate::paths::harness_config_file() {
        Some(path) => load_harness_settings_with_source_and_cli_overrides_in(
            &dirs,
            HarnessConfigSource::File(&path),
            &[],
            &[],
        ),
        None => load_harness_settings_in(&dirs),
    }
}

/// Discovers harness configuration and any fallback profile in an explicit
/// layout.
pub fn load_harness_settings_in(dirs: &TauDirs) -> Result<HarnessSettings, SettingsError> {
    load_harness_settings_with_cli_overrides_in(dirs, &[], &[])
}

/// Like [`load_harness_settings_in`], then applies role CLI overrides in order.
pub fn load_harness_settings_with_role_overrides_in(
    dirs: &TauDirs,
    role_overrides: &[RoleCliOverride],
) -> Result<HarnessSettings, SettingsError> {
    load_harness_settings_with_cli_overrides_in(dirs, role_overrides, &[])
}

/// Like [`load_harness_settings_in`], then applies role and harness config CLI
/// overrides in order. Harness config overrides are layered last and use normal
/// dotted config paths such as
/// `extensions.core-shell.config.working_directory`.
pub fn load_harness_settings_with_cli_overrides_in(
    dirs: &TauDirs,
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<HarnessSettings, SettingsError> {
    let profile = default_profile_in(dirs)
        .and_then(|profile| profile.map(ProfileSelection::try_from).transpose())?;
    load_harness_settings_with_profile_and_cli_overrides_in(
        dirs,
        profile.as_ref(),
        role_overrides,
        harness_config_overrides,
    )
}

/// Reads the top-level profile fallback from built-in, user, and drop-in base
/// layers without applying any profile or command-line override.
///
/// An absent or explicit-null value selects no profile. A nonempty value names
/// one profile after trimming surrounding ASCII spaces/tabs. It rejects commas
/// so its exact one-name selection round-trips through [`TAU_PROFILE_ENV`].
pub fn default_profile_in(dirs: &TauDirs) -> Result<Option<ProfileName>, SettingsError> {
    let fallback: HarnessDefaultProfile = load_yaml_layered_with_builtin_and_harness_overrides(
        BUILT_IN_HARNESS_YAML,
        dirs.config_dir.as_deref(),
        &yaml_layer_paths(dirs.config_dir.as_deref(), "harness")?,
        &[],
        &[],
    )?;
    fallback
        .default_profile
        .map(parse_default_profile_name)
        .transpose()
}

/// Parses one base-configured fallback profile without accepting list syntax.
fn parse_default_profile_name(value: String) -> Result<ProfileName, SettingsError> {
    let name = value.trim_matches([' ', '\t']);
    if name.contains(',') || name.chars().all(char::is_whitespace) {
        return Err(SettingsError::Config(config::ConfigError::Message(
            "default_profile must name exactly one profile".to_owned(),
        )));
    }
    ProfileName::parse(name)
}

/// Loads settings with an optional explicitly supplied profile selection after
/// file layers and before command-line configuration and role overrides.
///
/// Callers that select profiles through process environment should resolve that
/// selection with [`selected_profile_in`] for the same directory layout and
/// pass the result here. This explicit boundary keeps deterministic callers
/// independent from ambient environment; `None` deliberately skips profile
/// layers.
pub fn load_harness_settings_with_profile_and_cli_overrides_in(
    dirs: &TauDirs,
    profile_selection: Option<&ProfileSelection>,
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<HarnessSettings, SettingsError> {
    load_harness_settings_with_source_and_cli_overrides_in(
        dirs,
        HarnessConfigSource::Discovered(profile_selection),
        role_overrides,
        harness_config_overrides,
    )
}

/// Selects the document layers below CLI harness overrides.
#[derive(Clone, Copy, Debug)]
pub enum HarnessConfigSource<'a> {
    /// Read the user config and drop-ins, followed by the resolved profiles.
    Discovered(Option<&'a ProfileSelection>),
    /// Read only this required YAML file above the built-in defaults.
    File(&'a Path),
}

/// Loads effective harness settings without changing any other Tau directories.
pub fn load_harness_settings_with_source_and_cli_overrides_in(
    dirs: &TauDirs,
    source: HarnessConfigSource<'_>,
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<HarnessSettings, SettingsError> {
    let (paths, profile_selection) = match source {
        HarnessConfigSource::Discovered(profile) => (
            yaml_layer_paths(dirs.config_dir.as_deref(), "harness")?,
            profile,
        ),
        HarnessConfigSource::File(path) => (vec![path.to_path_buf()], None),
    };
    let profiles = match profile_selection {
        Some(selection) => load_harness_profile_layers(dirs, selection)?,
        None => Vec::new(),
    };
    let aliases: HarnessAliasesWire = load_yaml_layered_with_builtin_and_harness_overrides(
        BUILT_IN_HARNESS_YAML,
        dirs.config_dir.as_deref(),
        &paths,
        &profiles,
        harness_config_overrides,
    )?;
    let mut settings: HarnessSettings = load_yaml_layered_with_builtin_and_harness_overrides(
        BUILT_IN_HARNESS_YAML,
        dirs.config_dir.as_deref(),
        &paths,
        &profiles,
        harness_config_overrides,
    )?;

    // Profiles can only add restrictions, never replace the effective ordinary
    // global/CLI list or another selected raw profile layer's additions.
    let mut seen = HashSet::new();
    settings.tool_policy.canonical_main_only.extend(
        profiles
            .iter()
            .flat_map(|profile| profile.tool_policy.canonical_main_only.iter().cloned()),
    );
    settings
        .tool_policy
        .canonical_main_only
        .retain(|name| seen.insert(name.clone()));

    // Generic YAML layering replaces arrays, but role metadata is additive.
    // Recompute it from raw source patches. Source order still controls patches
    // at one scope, while scope precedence controls the result across sources:
    // all agent defaults, then all group defaults, then all role overrides.
    let mut role_settings = HarnessSettings::built_in();
    role_settings.roles.clear();
    role_settings.role_groups.clear();
    role_settings.prompt_fragments.clear();
    role_settings.required_skills.clear();
    role_settings.context_size_alerts.clear();

    let mut role_layers = vec![parse_built_in_yaml::<HarnessRoleOverrides>(
        "built-in.harness.yaml",
        BUILT_IN_HARNESS_YAML,
    )];
    role_layers.extend(load_yaml_layer_files::<HarnessRoleOverrides>(
        dirs.config_dir.as_deref(),
        &paths,
    )?);
    role_layers.extend(profiles.into_iter().map(|profile| HarnessRoleOverrides {
        agents: profile.agents.into(),
    }));
    role_layers.extend(harness_role_cli_override_layers(
        harness_config_overrides,
        dirs.config_dir.as_deref(),
    )?);
    let mut effective_agent_defaults = AgentRole {
        enable: Some(true),
        visible: Some(true),
        ..AgentRole::default()
    };
    for overrides in &role_layers {
        let agent_defaults = overrides.agents.role_defaults();
        effective_agent_defaults.apply_patch(&agent_defaults);
        role_settings.apply_prompt_fragment_overrides(overrides.agents.prompt_fragments.clone());
        role_settings.apply_required_skill_overrides(overrides.agents.required_skills.clone());
        role_settings
            .apply_context_size_alert_overrides(overrides.agents.context_size_alerts.clone());
    }
    for overrides in &role_layers {
        role_settings
            .apply_role_group_members(&overrides.agents.role_groups, &effective_agent_defaults)?;
    }
    for overrides in &role_layers {
        role_settings.apply_role_group_defaults(&overrides.agents.role_groups);
    }
    for overrides in &role_layers {
        role_settings.apply_role_overrides(&overrides.agents.role_groups);
    }
    role_settings.apply_role_cli_overrides(role_overrides)?;
    role_settings.remove_disabled_roles();
    role_settings.apply_agent_globals_to_roles();
    role_settings.validate_context_size_alerts()?;
    role_settings.validate_web_tools()?;
    settings.prompt_fragments = role_settings.prompt_fragments;
    settings.required_skills = role_settings.required_skills;
    settings.context_size_alerts = role_settings.context_size_alerts;
    settings.roles = role_settings.roles;
    settings.role_groups = role_settings.role_groups;
    settings.validate_main_role()?;
    resolve_model_references(&mut settings, &aliases.aliases, dirs.state_dir.as_deref())?;
    Ok(settings)
}

/// Resolves every effective static role model and validates the complete alias
/// graphs, including entries that no role currently uses.
fn resolve_model_references(
    settings: &mut HarnessSettings,
    aliases: &ModelReferenceAliases,
    state_dir: Option<&Path>,
) -> Result<(), SettingsError> {
    use crate::provider_aliases::ProviderAliases;
    settings.provider_aliases = ProviderAliases::load(aliases.providers.clone(), state_dir)?;
    validate_alias_graph(&aliases.models)
        .map_err(|path| SettingsError::ModelAliasCycle { path })?;
    for role in settings.roles.values_mut() {
        let Some(model) = role.model.take() else {
            continue;
        };
        role.model = Some(ModelId::new(
            model.provider,
            resolve_alias(&aliases.models, &model.model),
        ));
    }
    Ok(())
}

/// Validates one complete alias graph so unused cycles cannot remain latent.
fn validate_alias_graph<T>(aliases: &BTreeMap<T, T>) -> Result<(), Vec<T>>
where
    T: Clone + Ord,
{
    for start in aliases.keys() {
        let mut path = Vec::new();
        let mut current = start;
        while let Some(next) = aliases.get(current) {
            if next == current {
                break;
            }
            if let Some(position) = path.iter().position(|seen| seen == current) {
                let mut cycle = path[position..].to_vec();
                cycle.push(current.clone());
                return Err(cycle);
            }
            path.push(current.clone());
            current = next;
        }
    }
    Ok(())
}

/// Follows one already-validated alias chain, treating an identity edge as an
/// explicit terminal reset.
fn resolve_alias<T>(aliases: &BTreeMap<T, T>, start: &T) -> T
where
    T: Clone + Ord,
{
    let mut current = start;
    while let Some(next) = aliases.get(current) {
        if next == current {
            break;
        }
        current = next;
    }
    current.clone()
}

/// Lower directional groups to the original wire fields before merging layers.
/// This keeps old files, selected profiles and dotted overrides interoperable.
fn normalize_directional_groups(
    map: &mut serde_json::Map<String, serde_json::Value>,
    source: &str,
) -> Result<(), SettingsError> {
    for (section, group, incoming, outgoing) in [
        (
            "inter_session",
            "notices",
            "incoming_notice",
            "outgoing_notice",
        ),
        (
            "agent_trace_export",
            "permissions",
            "by_writer",
            "by_reader",
        ),
    ] {
        let Some(fields) = map
            .get_mut(section)
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        let Some(value) = fields.remove(group) else {
            continue;
        };
        let invalid = || {
            SettingsError::Config(config::ConfigError::Message(format!(
                "{source}: expected incoming/outgoing keys in {section}.{group} without duplicate legacy fields"
            )))
        };
        let serde_json::Value::Object(values) = value else {
            return Err(invalid());
        };
        for (key, value) in values {
            let name = match key.as_str() {
                "incoming" => incoming,
                "outgoing" => outgoing,
                _ => return Err(invalid()),
            };
            if fields.insert(name.into(), value).is_some() {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn normalize_harness_config_value(
    value: &mut serde_json::Value,
    source: &str,
    config_dir: Option<&Path>,
) -> Result<(), SettingsError> {
    let serde_json::Value::Object(map) = value else {
        return Ok(());
    };
    normalize_directional_groups(map, source)?;
    if let Some(serde_json::Value::Object(profiles)) = map.get_mut("profiles") {
        for (name, value) in profiles {
            if let Some(fields) = value.as_object_mut() {
                normalize_directional_groups(fields, &format!("{source} profiles.{name}"))?;
            }
        }
    }
    validate_retention_config_values(map, source)?;
    if let Some(value) = map.get("blob_limits") {
        serde_json::from_value::<tau_proto::BlobLimits>(value.clone()).map_err(|error| {
            SettingsError::Config(config::ConfigError::Message(format!(
                "{source}: invalid `blob_limits`: {error}"
            )))
        })?;
    }
    normalize_prompt_fragment_text_files(map, source, config_dir)
}

/// Replaces configured prompt-fragment `textFile` paths with their UTF-8 text.
///
/// The public effective schema continues to contain only inline fragment text,
/// so file-backed fragments retain the existing additive role-layer semantics.
fn normalize_prompt_fragment_text_files(
    root: &mut serde_json::Map<String, serde_json::Value>,
    source: &str,
    config_dir: Option<&Path>,
) -> Result<(), SettingsError> {
    if let Some(agents) = root.get_mut("agents") {
        normalize_agent_prompt_fragment_text_files(
            agents,
            "agents",
            source,
            PromptFragmentTextFileResolution::Load(config_dir),
        )?;
    }
    if let Some(serde_json::Value::Object(profiles)) = root.get_mut("profiles") {
        for (profile_name, profile) in profiles {
            let serde_json::Value::Object(profile) = profile else {
                continue;
            };
            if let Some(agents) = profile.get_mut("agents") {
                normalize_agent_prompt_fragment_text_files(
                    agents,
                    &format!("profiles.{profile_name}.agents"),
                    source,
                    PromptFragmentTextFileResolution::ValidateOnly,
                )?;
            }
        }
    }
    Ok(())
}

/// Whether a prompt-fragment file is loaded or only schema-validated.
#[derive(Clone, Copy)]
enum PromptFragmentTextFileResolution<'a> {
    /// Read the file, resolving relative paths against the optional config dir.
    Load(Option<&'a Path>),
    /// Validate the source shape without reading an unselected profile's file.
    ValidateOnly,
}

/// Resolves prompt-fragment text sources at agent, group, and role scopes.
fn normalize_agent_prompt_fragment_text_files(
    agents: &mut serde_json::Value,
    path: &str,
    source: &str,
    resolution: PromptFragmentTextFileResolution<'_>,
) -> Result<(), SettingsError> {
    let serde_json::Value::Object(agents) = agents else {
        return Ok(());
    };
    if let Some(fragments) = agents.get_mut("prompt_fragments") {
        normalize_prompt_fragment_list(
            fragments,
            &format!("{path}.prompt_fragments"),
            source,
            resolution,
        )?;
    }
    let Some(serde_json::Value::Object(groups)) = agents.get_mut("role_groups") else {
        return Ok(());
    };
    for (group_name, group) in groups {
        let serde_json::Value::Object(group) = group else {
            continue;
        };
        let group_path = format!("{path}.role_groups.{group_name}");
        if let Some(fragments) = group.get_mut("prompt_fragments") {
            normalize_prompt_fragment_list(
                fragments,
                &format!("{group_path}.prompt_fragments"),
                source,
                resolution,
            )?;
        }
        let Some(serde_json::Value::Object(roles)) = group.get_mut("roles") else {
            continue;
        };
        for (role_name, role) in roles {
            let serde_json::Value::Object(role) = role else {
                continue;
            };
            if let Some(fragments) = role.get_mut("prompt_fragments") {
                normalize_prompt_fragment_list(
                    fragments,
                    &format!("{group_path}.roles.{role_name}.prompt_fragments"),
                    source,
                    resolution,
                )?;
            }
        }
    }
    Ok(())
}

/// Resolves every `textFile` in one prompt-fragment list.
fn normalize_prompt_fragment_list(
    fragments: &mut serde_json::Value,
    path: &str,
    source: &str,
    resolution: PromptFragmentTextFileResolution<'_>,
) -> Result<(), SettingsError> {
    let serde_json::Value::Array(fragments) = fragments else {
        return Ok(());
    };
    for (index, fragment) in fragments.iter_mut().enumerate() {
        let serde_json::Value::Object(fragment) = fragment else {
            continue;
        };
        let fragment_path = format!("{path}.{index}");
        if fragment.contains_key("text") && fragment.contains_key("textFile") {
            return Err(SettingsError::Config(config::ConfigError::Message(
                format!(
                    "{source}: `{fragment_path}.text` and `{fragment_path}.textFile` are mutually exclusive"
                ),
            )));
        }
        let Some(text_file) = fragment.remove("textFile") else {
            continue;
        };
        let serde_json::Value::String(text_file) = text_file else {
            return Err(SettingsError::Config(config::ConfigError::Message(
                format!("{source}: `{fragment_path}.textFile` must be a path string"),
            )));
        };
        if matches!(resolution, PromptFragmentTextFileResolution::ValidateOnly) {
            fragment.insert("text".to_owned(), serde_json::Value::String(String::new()));
            continue;
        }
        let PromptFragmentTextFileResolution::Load(config_dir) = resolution else {
            unreachable!("validate-only resolution handled above");
        };
        let configured_path = Path::new(&text_file);
        let path = if configured_path.is_absolute() {
            configured_path.to_owned()
        } else {
            let Some(config_dir) = config_dir else {
                return Err(SettingsError::Config(config::ConfigError::Message(
                    format!(
                        "{source}: relative `{fragment_path}.textFile` requires a Tau config directory"
                    ),
                )));
            };
            config_dir.join(configured_path)
        };
        let text = std::fs::read_to_string(&path).map_err(|error| {
            SettingsError::Config(config::ConfigError::Message(format!(
                "{source}: failed to read `{fragment_path}.textFile` {}: {error}",
                path.display()
            )))
        })?;
        fragment.insert("text".to_owned(), serde_json::Value::String(text));
    }
    Ok(())
}

fn validate_retention_config_values(
    map: &serde_json::Map<String, serde_json::Value>,
    source: &str,
) -> Result<(), SettingsError> {
    for key in [
        "session_retention",
        "session_idle_shutdown",
        "agent_idle_unload",
        "agent_retention",
        "diagnostic_retention",
        "blob_retention",
    ] {
        let Some(value) = map.get(key) else {
            continue;
        };
        match value {
            serde_json::Value::Null => {}
            serde_json::Value::String(value) => {
                value.parse::<RetentionDuration>().map_err(|error| {
                    SettingsError::Config(config::ConfigError::Message(format!(
                        "{source}: invalid `{key}`: {error}"
                    )))
                })?;
            }
            _ => {
                return Err(SettingsError::Config(config::ConfigError::Message(
                    format!("{source}: invalid `{key}`: expected a duration string or null"),
                )));
            }
        }
    }
    Ok(())
}

fn load_yaml_layered_with_builtin_and_harness_overrides<T: for<'de> Deserialize<'de>>(
    built_in_text: &'static str,
    dir: Option<&Path>,
    paths: &[PathBuf],
    profiles: &[HarnessProfile],
    overrides: &[HarnessConfigCliOverride],
) -> Result<T, SettingsError> {
    let mut builder = config::Config::builder().add_source(normalized_harness_yaml_source(
        built_in_text,
        "built-in harness config",
        dir,
    )?);
    for path in paths {
        let text = std::fs::read_to_string(path).map_err(|err| {
            SettingsError::Config(config::ConfigError::Message(format!(
                "failed to read {}: {err}",
                path.display()
            )))
        })?;
        builder = builder.add_source(normalized_harness_yaml_source(
            &text,
            &format!("harness config {}", path.display()),
            dir,
        )?);
    }
    for profile in profiles {
        builder = builder.add_source(profile_config_source(profile)?);
    }
    let normalized_overrides = normalized_harness_config_overrides(overrides)?;
    for override_ in &normalized_overrides {
        builder = builder.add_source(harness_config_override_source(override_, dir)?);
    }
    let config = builder.build()?;
    let value: serde_json::Value = config.try_deserialize()?;
    serde_json::from_value(value)
        .map_err(|error| SettingsError::Config(config::ConfigError::Message(error.to_string())))
}

/// Serializes the intentionally small non-role-replay subset of a selected
/// profile.
///
/// Tool restrictions are deliberately excluded: generic array replacement would
/// let later profiles or CLI layers remove them. The loader unions raw layers.
fn profile_config_source(
    profile: &HarnessProfile,
) -> Result<config::File<config::FileSourceString, config::FileFormat>, SettingsError> {
    let extensions = profile
        .extensions
        .iter()
        .map(|(name, patch)| {
            let mut value = serde_json::Map::new();
            if let Some(enable) = patch.enable {
                value.insert("enable".to_owned(), serde_json::Value::Bool(enable));
            }
            if let Some(prefix) = &patch.prefix {
                value.insert("prefix".to_owned(), serde_json::json!(prefix));
            }
            if let Some(config) = &patch.config {
                value.insert("config".to_owned(), config.clone());
            }
            (name.clone(), serde_json::Value::Object(value))
        })
        .collect::<serde_json::Map<_, _>>();
    let mut values = serde_json::Map::new();
    if let Some(codemode) = &profile.codemode {
        values.insert("codemode".to_owned(), codemode.profile_config());
    }
    if let Some(tau_state_access) = profile.tau_state_access {
        values.insert(
            "tau_state_access".to_owned(),
            serde_json::to_value(tau_state_access).map_err(|error| {
                SettingsError::Config(config::ConfigError::Message(format!(
                    "failed to serialize selected profile Tau-state access: {error}"
                )))
            })?,
        );
    }
    if let Some(inter_session) = &profile.inter_session {
        values.insert(
            "inter_session".to_owned(),
            serde_json::to_value(inter_session).map_err(|error| {
                SettingsError::Config(config::ConfigError::Message(format!(
                    "failed to serialize selected profile inter-session policy: {error}"
                )))
            })?,
        );
    }
    values.insert(
        "aliases".to_owned(),
        serde_json::to_value(&profile.aliases).map_err(|error| {
            SettingsError::Config(config::ConfigError::Message(format!(
                "failed to serialize selected profile aliases: {error}"
            )))
        })?,
    );
    values.insert(
        "extensions".to_owned(),
        serde_json::Value::Object(extensions),
    );
    if !profile.timers.is_empty() {
        values.insert(
            "timers".to_owned(),
            serde_json::Value::Object(profile.timers.clone()),
        );
    }
    let value = serde_json::Value::Object(values);
    let yaml = serde_yaml_ng::to_string(&value).map_err(|error| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "failed to serialize selected profile settings: {error}"
        )))
    })?;
    Ok(config::File::from_str(&yaml, config::FileFormat::Yaml).required(true))
}

/// Loads every selected profile from every built-in/user/drop-in source in
/// selection order.
///
/// Keeping these patches separate preserves additive role semantics and
/// relative provider-setting resolution across profile definitions.
fn load_harness_profile_layers(
    dirs: &TauDirs,
    selection: &ProfileSelection,
) -> Result<Vec<HarnessProfile>, SettingsError> {
    let mut profiles = Vec::new();
    for name in selection.names() {
        profiles.extend(load_harness_profile_layers_for_name(dirs, name)?);
    }
    Ok(profiles)
}

/// Loads one named profile from every built-in/user/drop-in source in order.
///
/// This deliberately replays a repeated name rather than sharing a parsed
/// patch: a duplicate selected profile is a later layer with normal merge
/// effects.
fn load_harness_profile_layers_for_name(
    dirs: &TauDirs,
    name: &ProfileName,
) -> Result<Vec<HarnessProfile>, SettingsError> {
    let mut profiles = Vec::new();
    if let Some(profile) = load_harness_profile_layer_for_name(
        BUILT_IN_HARNESS_YAML,
        "built-in harness config",
        dirs.config_dir.as_deref(),
        name,
    )? {
        profiles.push(profile);
    }
    for path in yaml_layer_paths(dirs.config_dir.as_deref(), "harness")? {
        let text = std::fs::read_to_string(&path).map_err(|err| {
            SettingsError::Config(config::ConfigError::Message(format!(
                "failed to read {}: {err}",
                path.display()
            )))
        })?;
        if let Some(profile) = load_harness_profile_layer_for_name(
            &text,
            &format!("harness config {}", path.display()),
            dirs.config_dir.as_deref(),
            name,
        )? {
            profiles.push(profile);
        }
    }
    if profiles.is_empty() {
        return Err(SettingsError::UnknownProfile(name.clone()));
    }
    Ok(profiles)
}

/// Lists base-layer extension names without validating a partial harness
/// configuration before profiles and CLI overrides have been applied.
pub fn base_harness_extension_names_in(dirs: &TauDirs) -> Result<BTreeSet<String>, SettingsError> {
    #[derive(Deserialize)]
    struct ExtensionNames {
        /// Keys are sufficient for validating selected profile targets.
        extensions: BTreeMap<String, serde::de::IgnoredAny>,
    }

    let base: ExtensionNames = load_yaml_layered_with_builtin_and_harness_overrides(
        BUILT_IN_HARNESS_YAML,
        dirs.config_dir.as_deref(),
        &yaml_layer_paths(dirs.config_dir.as_deref(), "harness")?,
        &[],
        &[],
    )?;
    Ok(base.extensions.into_keys().collect())
}

/// Returns every extension override target from the selected raw profile.
///
/// Harness startup validates these names against its built-in extension set and
/// the base configured extension table before it applies the profile.
pub fn profile_extension_names_in(
    dirs: &TauDirs,
    name: &ProfileName,
) -> Result<BTreeSet<String>, SettingsError> {
    Ok(load_harness_profile_layers_for_name(dirs, name)?
        .into_iter()
        .flat_map(|profile| profile.extensions.into_keys())
        .collect())
}

/// Parses one selected profile from a harness configuration source.
///
/// Unselected profile bodies remain inert, including their `textFile` paths.
fn load_harness_profile_layer_for_name(
    text: &str,
    description: &str,
    config_dir: Option<&Path>,
    name: &ProfileName,
) -> Result<Option<HarnessProfile>, SettingsError> {
    let mut root: serde_json::Value = serde_yaml_ng::from_str(text).map_err(|error| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "failed to parse {description}: {error}"
        )))
    })?;
    let Some(profile) = root
        .as_object_mut()
        .and_then(|root| root.get_mut("profiles"))
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|profiles| profiles.remove(name.as_str()))
    else {
        return Ok(None);
    };
    let mut profile = profile;
    if let Some(map) = profile.as_object_mut() {
        normalize_directional_groups(map, description)?;
    }
    if let Some(agents) = profile
        .as_object_mut()
        .and_then(|profile| profile.get_mut("agents"))
    {
        normalize_agent_prompt_fragment_text_files(
            agents,
            &format!("profiles.{}.agents", name.as_str()),
            description,
            PromptFragmentTextFileResolution::Load(config_dir),
        )?;
    }
    serde_json::from_value(profile).map(Some).map_err(|error| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "failed to parse profile `{}` in {description}: {error}",
            name.as_str()
        )))
    })
}

fn normalized_harness_yaml_source(
    text: &str,
    description: &str,
    config_dir: Option<&Path>,
) -> Result<config::File<config::FileSourceString, config::FileFormat>, SettingsError> {
    let mut value: serde_json::Value = serde_yaml_ng::from_str(text).map_err(|err| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "failed to parse {description}: {err}"
        )))
    })?;
    if value.is_null() {
        value = serde_json::Value::Object(serde_json::Map::new());
    }
    normalize_harness_config_value(&mut value, description, config_dir)?;
    let normalized = serde_yaml_ng::to_string(&value).map_err(|err| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "failed to normalize {description}: {err}"
        )))
    })?;
    Ok(config::File::from_str(&normalized, config::FileFormat::Yaml).required(true))
}

fn harness_role_cli_override_layers(
    overrides: &[HarnessConfigCliOverride],
    config_dir: Option<&Path>,
) -> Result<Vec<HarnessRoleOverrides>, SettingsError> {
    let normalized_overrides = normalized_harness_config_overrides(overrides)?;
    let mut layers = Vec::new();
    for override_ in &normalized_overrides {
        let layer: HarnessRoleOverrides = config::Config::builder()
            .add_source(harness_config_override_source(override_, config_dir)?)
            .build()?
            .try_deserialize()?;
        layers.push(layer);
    }
    Ok(layers)
}

fn harness_config_override_source(
    override_: &HarnessConfigCliOverride,
    config_dir: Option<&Path>,
) -> Result<config::File<config::FileSourceString, config::FileFormat>, SettingsError> {
    let yaml: serde_json::Value = serde_yaml_ng::from_str(&override_.raw_value).map_err(|err| {
        SettingsError::InvalidHarnessConfigCliOverride(format!(
            "{}: failed to parse value as YAML: {err}",
            override_.key
        ))
    })?;
    let mut value = nested_harness_override_value(&override_.key, yaml);
    normalize_harness_config_value(
        &mut value,
        &format!("CLI override `{}`", override_.key),
        config_dir,
    )?;
    let normalized = serde_yaml_ng::to_string(&value).map_err(|err| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "failed to normalize CLI override `{}`: {err}",
            override_.key
        )))
    })?;
    Ok(config::File::from_str(&normalized, config::FileFormat::Yaml).required(true))
}

fn nested_harness_override_value(key: &str, value: serde_json::Value) -> serde_json::Value {
    key.split('.').rev().fold(value, |value, key| {
        let mut map = serde_json::Map::new();
        map.insert(key.to_owned(), value);
        serde_json::Value::Object(map)
    })
}

fn normalized_harness_config_overrides(
    overrides: &[HarnessConfigCliOverride],
) -> Result<Vec<HarnessConfigCliOverride>, SettingsError> {
    Ok(overrides.to_vec())
}

/// Stacks an embedded built-in YAML string underneath the user's files.
/// `T` therefore doesn't need a `Default` impl — the built-in layer always
/// supplies every required field.
fn load_yaml_layered_with_builtin<T: for<'de> Deserialize<'de>>(
    built_in_text: &'static str,
    dir: Option<&Path>,
    name: &str,
) -> Result<T, SettingsError> {
    let builder = config::Config::builder()
        .add_source(config::File::from_str(built_in_text, config::FileFormat::Yaml).required(true));
    let builder = add_yaml_file_sources(builder, dir, name)?;
    builder
        .build()?
        .try_deserialize()
        .map_err(SettingsError::from)
}

fn load_yaml_layer_files<T: for<'de> Deserialize<'de>>(
    dir: Option<&Path>,
    paths: &[PathBuf],
) -> Result<Vec<T>, SettingsError> {
    paths
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path).map_err(|error| {
                SettingsError::Config(config::ConfigError::Message(format!(
                    "failed to read {}: {error}",
                    path.display()
                )))
            })?;
            config::Config::builder()
                .add_source(normalized_harness_yaml_source(
                    &text,
                    &path.display().to_string(),
                    dir,
                )?)
                .build()?
                .try_deserialize()
                .map_err(SettingsError::from)
        })
        .collect()
}

fn add_yaml_file_sources(
    mut builder: config::ConfigBuilder<config::builder::DefaultState>,
    dir: Option<&Path>,
    name: &str,
) -> Result<config::ConfigBuilder<config::builder::DefaultState>, SettingsError> {
    for path in yaml_layer_paths(dir, name)? {
        builder = builder.add_source(
            config::File::from(path)
                .format(config::FileFormat::Yaml)
                .required(true),
        );
    }
    Ok(builder)
}

fn yaml_layer_paths(dir: Option<&Path>, name: &str) -> Result<Vec<PathBuf>, SettingsError> {
    let Some(dir) = dir else {
        return Ok(Vec::new());
    };

    let mut paths = Vec::new();
    let base_path = dir.join(format!("{name}.yaml"));
    if base_path.try_exists().map_err(|err| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "failed to check {}: {err}",
            base_path.display()
        )))
    })? {
        paths.push(base_path);
    }

    let drop_dir = dir.join(format!("{name}.d"));
    let Some(metadata) = std::fs::metadata(&drop_dir).map(Some).or_else(|err| {
        if err.kind() == path_std_io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(SettingsError::Config(config::ConfigError::Message(
                format!("failed to inspect {}: {err}", drop_dir.display()),
            )))
        }
    })?
    else {
        return Ok(paths);
    };
    if !metadata.is_dir() {
        return Err(SettingsError::Config(config::ConfigError::Message(
            format!("{} exists but is not a directory", drop_dir.display()),
        )));
    }

    let mut drop_in_paths = Vec::new();
    for entry in std::fs::read_dir(&drop_dir).map_err(|err| {
        SettingsError::Config(config::ConfigError::Message(format!(
            "failed to read {}: {err}",
            drop_dir.display()
        )))
    })? {
        let entry = entry.map_err(|err| {
            SettingsError::Config(config::ConfigError::Message(format!(
                "failed to read an entry in {}: {err}",
                drop_dir.display()
            )))
        })?;
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|ext| ext == "yaml" || ext == "yml")
        {
            drop_in_paths.push(path);
        }
    }
    drop_in_paths.sort();
    paths.extend(drop_in_paths);
    Ok(paths)
}

#[cfg(test)]
mod tests;
