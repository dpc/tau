//! Loading and resolving harness/extension configuration on startup.
//!
//! Owns the resolved-configuration types ([`Config`], [`ExtensionConfig`]),
//! the built-in extension list, and
//! the resolver that merges the user's
//! [`tau_config::settings::HarnessSettings`] on top of the built-ins. The wire
//! schema for `harness.yaml` lives in `tau-config`; this module turns that
//! schema into something the harness can spawn.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::Duration;
use std::{fmt, sync as path_std_sync};

use tau_config::settings as path_tau_config_settings;
use tau_config::settings::{
    BuiltinComponentIdentity, ExtensionCliOverride, ExtensionEntry, ExtensionSecretEntry,
    HarnessConfigCliOverride, HarnessConfigSource, HarnessSettings, ProfileSelection,
    RoleCliOverride, SettingsError,
};

const TEST_DUMMY_EXTENSION_NAME: &str = "test-dummy";

/// The resolved harness configuration handed to the daemon.
#[derive(Clone, Debug)]
pub struct Config {
    /// Enabled extensions that should be spawned unless skipped later by
    /// secrets.
    pub extensions: BTreeMap<String, ExtensionConfig>,
    /// Mandatory startup diagnostics for optional extensions skipped during
    /// configuration.
    pub extension_startup_diagnostics: Vec<ExtensionStartupDiagnostic>,
    /// Complete accepted harness settings from which this launch configuration
    /// was resolved.
    pub(crate) harness_settings: HarnessSettings,
    /// Whether startup selected a required YAML file instead of discovery.
    pub(crate) explicit_harness_config: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            extensions: BTreeMap::new(),
            extension_startup_diagnostics: Vec::new(),
            harness_settings: HarnessSettings::built_in(),
            explicit_harness_config: false,
        }
    }
}

/// Replayable startup diagnostic for an extension startup decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtensionStartupDiagnostic {
    /// Extension config key that the diagnostic is about.
    pub extension: String,
    /// User-visible explanation safe to publish as mandatory `harness.notice`.
    pub message: String,
    /// Typed decision that selects the notice kind and presentation.
    pub kind: ExtensionStartupDiagnosticKind,
}

/// Reason the harness publishes one extension startup diagnostic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtensionStartupDiagnosticKind {
    /// An optional extension could not start and was skipped.
    OptionalSkip,
    /// Mutable profiles still live under the legacy state directory.
    LegacyProviderState,
}

/// One configured extension process, after merging built-in defaults
/// and user overrides. Ready to spawn, with any global outer prefix already
/// part of the executable and arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub role: Option<String>,
    /// Resolved Tau-owned component authority, absent for external commands.
    pub component: Option<BuiltinComponentIdentity>,
    /// Immutable structural tool prefix assigned to this instance.
    pub tool_prefix: Option<tau_proto::ToolNamePrefix>,
    /// Whether harness startup requires this extension to initialize.
    pub require: bool,
    /// Maximum time from successful supervised spawn until the extension sends
    /// its initial `Ready`.
    pub startup_timeout: Duration,
    /// Current working directory used when starting the extension process. When
    /// absent, the child inherits the harness process working directory.
    pub cwd: Option<PathBuf>,
    /// Config object handed to the extension via
    /// `LifecycleConfigure`. Defaults to an empty object so
    /// extensions always see a value.
    pub config: serde_json::Value,
    /// Secret declarations authorized for this extension.
    pub secrets: BTreeMap<String, ExtensionSecretEntry>,
    /// Global filesystem isolation policy captured at startup, including for
    /// respawns.
    pub extension_filesystem_isolation: path_tau_config_settings::ExtensionFilesystemIsolation,
    /// Tau-state presentation when the harness owns filesystem isolation.
    pub tau_state_access: path_tau_config_settings::TauStateAccess,
    /// Effective Tau harness runtime socket presentation for this extension.
    pub tau_runtime_socket_access: path_tau_config_settings::TauRuntimeSocketAccess,
}

/// Extension configuration supplied by Tau. Used by [`resolve_extensions`] to
/// seed the table before applying user overrides. The executable can be either
/// a bundled Tau component or a separately installed command. argv =
/// `prefix ++ command ++ suffix`.
pub struct BuiltinExtension {
    pub name: String,
    pub prefix: Vec<String>,
    pub command: Vec<String>,
    pub suffix: Vec<String>,
    pub role: Option<String>,
    /// Built-in default current working directory for this extension.
    pub cwd: Option<PathBuf>,
    pub enable: bool,
    /// Whether this built-in must initialize when enabled.
    pub require: bool,
    /// Maximum time from successful supervised spawn until this built-in sends
    /// its initial `Ready`.
    pub startup_timeout: Duration,
    /// Built-in default config for this extension, merged below any
    /// user-provided `config: { … }` object in `harness.yaml`.
    pub config: serde_json::Value,
    /// Built-in secret declarations for this extension.
    pub secrets: BTreeMap<String, ExtensionSecretEntry>,
}

/// Error returned by [`resolve_extensions`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolveExtensionsError {
    /// A required enabled extension has no valid command-slot executable.
    /// Optional entries with the same invalid command slot are omitted with
    /// startup diagnostics instead. An argv wrapper prefix cannot satisfy this
    /// requirement.
    EmptyCommand(String),
    /// An extension startup deadline is outside Tau's bounded configuration
    /// range.
    InvalidStartupTimeout {
        /// Configured extension identity.
        name: String,
        /// Configured timeout in seconds.
        seconds: u64,
    },
    /// A CLI override named an extension absent from built-ins and user config.
    UnknownCliOverride(String),
    /// The public environment override named an unavailable extension.
    UnknownEnvironmentOverride(String),
}

impl fmt::Display for ResolveExtensionsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCommand(name) => write!(
                f,
                "required extension {name:?} has an empty `extensions.{name}.command`; set it to an executable, omit it and set a non-empty `extensions.{name}.suffix` to run a Tau subcommand, or disable the extension",
            ),
            Self::InvalidStartupTimeout { name, seconds } => write!(
                f,
                "extension `{name}` has invalid `extensions.{name}.startup_timeout_seconds` value {seconds}; expected an integer from 1 through 3600"
            ),
            Self::UnknownCliOverride(name) => {
                write!(f, "unknown extension in CLI override: `{name}`")
            }
            Self::UnknownEnvironmentOverride(name) => write!(
                f,
                "unknown extension in {}: `{name}`",
                tau_config::settings::TAU_ENABLE_EXTENSIONS_ENV
            ),
        }
    }
}

impl std::error::Error for ResolveExtensionsError {}

#[derive(Debug)]
struct ResolvedExtension {
    prefix: Vec<String>,
    /// Presence-aware command slot. `None` permits current-Tau piggybacking
    /// when `suffix` is nonempty; `Some([])` is an explicitly invalid empty
    /// command.
    command: Option<Vec<String>>,
    suffix: Vec<String>,
    enable: bool,
    require: bool,
    startup_timeout: Duration,
    role: Option<String>,
    /// Tau-owned component authority retained only while the resolved
    /// command provenance remains built-in/current-Tau and its suffix
    /// identifies that exact component. Explicit command replacement clears
    /// it.
    component: Option<BuiltinComponentIdentity>,
    tool_prefix: Option<tau_proto::ToolNamePrefix>,
    cwd: Option<PathBuf>,
    config: serde_json::Value,
    secrets: BTreeMap<String, ExtensionSecretEntry>,
    /// Effective policy after global and instance configuration resolution.
    tau_state_access: path_tau_config_settings::TauStateAccess,
    /// Effective runtime socket policy after instance configuration resolution.
    tau_runtime_socket_access: path_tau_config_settings::TauRuntimeSocketAccess,
}

/// Merge user-provided `extensions` entries on top of the supplied
/// built-in extensions and produce a flat list of [`ExtensionConfig`]s ready
/// for the harness to spawn.
/// Per-key merging:
/// - Field-level overlay for built-in keys: only fields the user explicitly set
///   (`Some(_)` after deserialization) replace the built-in's value. Absent
///   fields keep the built-in's defaults.
/// - User keys not in the built-in list are added as-is. Their `enable` and
///   `require` fields both default to `true`.
/// - Entries with a resolved `enable: false` are dropped before command
///   validation, secret resolution, and spawn.
/// - A nonempty explicit command is preserved. An omitted command with a
///   nonempty suffix uses the current Tau executable; an explicit empty command
///   or omitted command with an empty suffix is invalid. `prefix` wraps a valid
///   command but cannot replace it. In external mode the global outer prefix
///   wraps the entire argv, including the per-extension prefix.
/// - Enabled required entries with invalid command slots are fatal. Enabled
///   optional entries with invalid command slots are omitted and reported
///   through diagnostics by
///   [`resolve_extensions_with_cli_overrides_and_diagnostics`].
///
/// Returns `Err` for enabled required entries that end up without a valid
/// command-slot executable after the merge. Disabled user-added entries are
/// inert and are
/// dropped before command validation. This wrapper discards diagnostics for
/// optional skipped entries; startup code should call
/// [`resolve_extensions_with_cli_overrides_and_diagnostics`] when those
/// diagnostics must be surfaced to users.
pub fn resolve_extensions(
    settings: &HarnessSettings,
    builtins: Vec<BuiltinExtension>,
) -> Result<Vec<ExtensionConfig>, ResolveExtensionsError> {
    resolve_extensions_with_cli_overrides(settings, builtins, &[])
}

pub fn resolve_extensions_with_cli_overrides(
    settings: &HarnessSettings,
    builtins: Vec<BuiltinExtension>,
    cli_overrides: &[ExtensionCliOverride],
) -> Result<Vec<ExtensionConfig>, ResolveExtensionsError> {
    Ok(
        resolve_extensions_with_cli_overrides_and_diagnostics(settings, builtins, cli_overrides)?
            .extensions,
    )
}

/// Resolved extension list with optional-extension startup diagnostics.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedExtensions {
    /// Enabled extensions to spawn.
    pub extensions: Vec<ExtensionConfig>,
    /// Mandatory warning diagnostics for optional entries skipped during
    /// resolution.
    pub diagnostics: Vec<ExtensionStartupDiagnostic>,
}

/// Resolve extensions like [`resolve_extensions_with_cli_overrides`], while
/// also returning mandatory warning startup diagnostics for optional entries
/// skipped during resolution. Harness startup must use this variant so
/// diagnostics can be published and replayed instead of silently discarded.
pub fn resolve_extensions_with_cli_overrides_and_diagnostics(
    settings: &HarnessSettings,
    builtins: Vec<BuiltinExtension>,
    cli_overrides: &[ExtensionCliOverride],
) -> Result<ResolvedExtensions, ResolveExtensionsError> {
    resolve_extensions_with_environment_and_cli_overrides(settings, builtins, &[], cli_overrides)
}

/// Resolve launch declarations without creating a harness, state or processes.
pub fn resolve_extensions_with_environment_and_cli_overrides(
    settings: &HarnessSettings,
    builtins: Vec<BuiltinExtension>,
    environment_names: &[String],
    cli_overrides: &[ExtensionCliOverride],
) -> Result<ResolvedExtensions, ResolveExtensionsError> {
    let (order, entries) =
        prepare_extension_entries(settings, builtins, environment_names, cli_overrides)?;
    resolved_extension_entries(order, entries, settings)
}

/// One discoverable origin whose declaration launch could not be resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct UnavailableInspectionExtension {
    /// Configured or explicitly requested instance, never a diagnostic payload.
    pub name: String,
    /// Config-owned classification, when the origin exists in configuration.
    pub role: Option<String>,
}

/// Pure inspection resolution preserves failures without changing startup's
/// fail-fast policy.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InspectionExtensions {
    /// Enabled origins with valid launch configuration.
    pub extensions: Vec<ExtensionConfig>,
    /// Discoverable origins that must receive a closed unavailable outcome.
    pub unavailable: Vec<UnavailableInspectionExtension>,
}

/// Resolve the normal launch settings, but retain every failed inspection
/// origin. Unknown overrides prevent all launches; their reports also retain
/// configured origins because the intended enabled selection could not be
/// established.
pub fn resolve_inspection_extensions(
    settings: &HarnessSettings,
    builtins: Vec<BuiltinExtension>,
    environment_names: &[String],
    cli_overrides: &[ExtensionCliOverride],
) -> InspectionExtensions {
    let mut origins: BTreeMap<String, Option<String>> = builtins
        .iter()
        .map(|entry| (entry.name.clone(), entry.role.clone()))
        .collect();
    for (name, entry) in &settings.extensions {
        let role = origins.entry(name.clone()).or_default();
        if entry.role.is_some() {
            role.clone_from(&entry.role);
        }
    }
    for name in environment_names
        .iter()
        .chain(cli_overrides.iter().filter_map(|entry| match entry {
            ExtensionCliOverride::Enable(name) | ExtensionCliOverride::Disable(name) => Some(name),
            ExtensionCliOverride::EnableAll | ExtensionCliOverride::DisableAll => None,
        }))
    {
        origins.entry(name.clone()).or_default();
    }
    let Ok((order, mut entries)) =
        prepare_extension_entries(settings, builtins, environment_names, cli_overrides)
    else {
        return InspectionExtensions {
            extensions: Vec::new(),
            unavailable: origins
                .into_iter()
                .map(|(name, role)| UnavailableInspectionExtension { name, role })
                .collect(),
        };
    };
    let mut result = InspectionExtensions::default();
    for name in order {
        let entry = entries.remove(&name).expect("seeded above");
        if !entry.enable {
            continue;
        }
        let role = entry.role.clone();
        match entry.into_enabled_extension_config(name.clone(), settings) {
            Ok(Some(extension)) => result.extensions.push(extension),
            Ok(None) | Err(_) => result
                .unavailable
                .push(UnavailableInspectionExtension { name, role }),
        }
    }
    result
}

/// Share all launch precedence rules between runtime and declaration
/// collection.
fn prepare_extension_entries(
    settings: &HarnessSettings,
    builtins: Vec<BuiltinExtension>,
    environment_names: &[String],
    cli_overrides: &[ExtensionCliOverride],
) -> Result<(Vec<String>, HashMap<String, ResolvedExtension>), ResolveExtensionsError> {
    // Keep the config → environment → CLI ordering aligned with
    // `SPEC-tau-harness-extension-lifecycle`.
    let (order, entries) =
        seed_builtin_extension_entries(builtins, settings.extension_launch.tau_state_access);
    let (order, mut entries) = apply_user_extension_entries(settings, order, entries);
    for (name, entry) in &settings.extensions {
        if entry.tau_state_access.is_none()
            && let Some(resolved) = entries.get_mut(name)
        {
            resolved.tau_state_access = settings.extension_launch.tau_state_access;
        }
    }
    for name in environment_names {
        let entry = entries
            .get_mut(name)
            .ok_or_else(|| ResolveExtensionsError::UnknownEnvironmentOverride(name.clone()))?;
        entry.enable = true;
    }
    let mut entries = apply_extension_cli_overrides(entries, cli_overrides)?;
    // Set the same codemode policy for inspection and runtime, even
    // under a provider alias. User config cannot override this private key.
    for entry in entries.values_mut() {
        if entry.component == Some(BuiltinComponentIdentity::Provider) {
            let mut config = match entry.config.take() {
                serde_json::Value::Object(config) => config,
                _ => serde_json::Map::new(),
            };
            config.insert(
                tau_config::settings::PROVIDER_CODEMODE_KEY.into(),
                settings.startup.codemode.provider_config(),
            );
            entry.config = serde_json::Value::Object(config);
        }
    }
    Ok((order, entries))
}

fn seed_builtin_extension_entries(
    builtins: Vec<BuiltinExtension>,
    tau_state_access: path_tau_config_settings::TauStateAccess,
) -> (Vec<String>, HashMap<String, ResolvedExtension>) {
    let order: Vec<String> = builtins.iter().map(|b| b.name.clone()).collect();
    let entries = builtins
        .into_iter()
        .map(|b| {
            let name = b.name.clone();
            (name, ResolvedExtension::from_builtin(b, tau_state_access))
        })
        .collect();

    (order, entries)
}

impl ResolvedExtension {
    fn from_builtin(
        builtin: BuiltinExtension,
        tau_state_access: path_tau_config_settings::TauStateAccess,
    ) -> Self {
        let component = BuiltinComponentIdentity::from_tau_owned_suffix(&builtin.suffix);
        Self {
            prefix: builtin.prefix,
            command: Some(builtin.command),
            suffix: builtin.suffix,
            enable: builtin.enable,
            require: builtin.require,
            startup_timeout: builtin.startup_timeout,
            role: builtin.role,
            component,
            tool_prefix: None,
            cwd: builtin.cwd,
            config: builtin.config,
            secrets: builtin.secrets,
            tau_state_access,
            tau_runtime_socket_access: path_tau_config_settings::TauRuntimeSocketAccess::Hidden,
        }
    }

    fn from_user_entry(user: &ExtensionEntry) -> Self {
        Self {
            prefix: user.prefix.clone().unwrap_or_default(),
            command: user.command.clone(),
            suffix: user.suffix.clone().unwrap_or_default(),
            enable: user.enable.unwrap_or(true),
            require: user.require.unwrap_or(true),
            startup_timeout: Duration::from_secs(
                user.startup_timeout_seconds
                    .unwrap_or(DEFAULT_EXTENSION_STARTUP_TIMEOUT_SECONDS),
            ),
            role: user.role.clone(),
            component: user
                .command
                .is_none()
                .then(|| {
                    BuiltinComponentIdentity::from_tau_owned_suffix(
                        user.suffix.as_deref().unwrap_or_default(),
                    )
                })
                .flatten(),
            tool_prefix: user.tool_prefix.clone().flatten(),
            cwd: user.cwd.clone().flatten(),
            config: user
                .config
                .clone()
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
            secrets: user.secrets.clone().unwrap_or_default(),
            tau_state_access: user.tau_state_access.unwrap_or_default(),
            tau_runtime_socket_access: user.tau_runtime_socket_access.unwrap_or_default(),
        }
    }

    fn apply_user_entry(&mut self, user: &ExtensionEntry) {
        if let Some(prefix) = user.prefix.as_ref() {
            self.prefix = prefix.clone();
        }
        if let Some(command) = user.command.as_ref() {
            self.command = Some(command.clone());
            self.component = None;
            // Setting `command` replaces the built-in's full argv tail.
            // `suffix` is cleared so users overriding only `command`
            // don't accidentally inherit the built-in's subcommand
            // tokens (e.g. `["component", "ext-provider-builtin"]`). Users
            // who want to keep them must set `suffix` explicitly below.
            self.suffix = Vec::new();
        }
        if let Some(suffix) = user.suffix.as_ref() {
            self.component = (self.component.is_some() || self.command.is_none())
                .then(|| BuiltinComponentIdentity::from_tau_owned_suffix(suffix))
                .flatten();
            self.suffix = suffix.clone();
        }
        if let Some(enable) = user.enable {
            self.enable = enable;
        }
        if let Some(require) = user.require {
            self.require = require;
        }
        if let Some(seconds) = user.startup_timeout_seconds {
            self.startup_timeout = Duration::from_secs(seconds);
        }
        if let Some(role) = user.role.as_ref() {
            self.role = Some(role.clone());
        }
        if let Some(tool_prefix) = user.tool_prefix.as_ref() {
            self.tool_prefix.clone_from(tool_prefix);
        }
        if let Some(cwd) = user.cwd.as_ref() {
            self.cwd = cwd.clone();
        }
        if let Some(over) = user.config.clone() {
            self.config = merge_json(self.config.take(), over);
        }
        if let Some(secrets) = user.secrets.as_ref() {
            self.secrets.extend(secrets.clone());
        }
        if let Some(tau_state_access) = user.tau_state_access {
            self.tau_state_access = tau_state_access;
        }
        if let Some(tau_runtime_socket_access) = user.tau_runtime_socket_access {
            self.tau_runtime_socket_access = tau_runtime_socket_access;
        }
    }

    fn into_enabled_extension_config(
        self,
        name: String,
        settings: &HarnessSettings,
    ) -> Result<Option<ExtensionConfig>, ResolveExtensionsError> {
        let timeout_seconds = self.startup_timeout.as_secs();
        if timeout_seconds == 0 || 3_600 < timeout_seconds {
            return Err(ResolveExtensionsError::InvalidStartupTimeout {
                name,
                seconds: timeout_seconds,
            });
        }
        let command = match self.command {
            Some(command) if command.first().is_some_and(|program| !program.is_empty()) => command,
            None if !self.suffix.is_empty() => vec![current_tau_executable()],
            Some(_) | None => {
                if self.require {
                    return Err(ResolveExtensionsError::EmptyCommand(name));
                }
                return Ok(None);
            }
        };
        let mut argv = settings.extension_launch.outer_prefix.clone();
        argv.extend(self.prefix);
        argv.extend(command);
        argv.extend(self.suffix);
        let (program, args) =
            split_extension_argv(argv).expect("validated command makes argv non-empty");

        Ok(Some(ExtensionConfig {
            name,
            command: program,
            args,
            role: self.role,
            component: self.component,
            tool_prefix: self.tool_prefix,
            require: self.require,
            startup_timeout: self.startup_timeout,
            cwd: self.cwd,
            config: self.config,
            secrets: self.secrets,
            extension_filesystem_isolation: settings.extension_launch.filesystem_isolation,
            tau_state_access: self.tau_state_access,
            tau_runtime_socket_access: self.tau_runtime_socket_access,
        }))
    }
}

fn apply_user_extension_entries(
    settings: &HarnessSettings,
    mut order: Vec<String>,
    mut entries: HashMap<String, ResolvedExtension>,
) -> (Vec<String>, HashMap<String, ResolvedExtension>) {
    let mut user_keys: Vec<&String> = settings.extensions.keys().collect();
    user_keys.sort();
    for name in user_keys {
        let user: &ExtensionEntry = &settings.extensions[name];
        match entries.get_mut(name) {
            Some(existing) => {
                existing.apply_user_entry(user);
            }
            None => {
                order.push(name.clone());
                entries.insert(name.clone(), ResolvedExtension::from_user_entry(user));
            }
        }
    }

    (order, entries)
}

fn apply_extension_cli_overrides(
    mut entries: HashMap<String, ResolvedExtension>,
    cli_overrides: &[ExtensionCliOverride],
) -> Result<HashMap<String, ResolvedExtension>, ResolveExtensionsError> {
    for override_ in cli_overrides {
        match override_ {
            ExtensionCliOverride::Enable(extension_name) => {
                let entry = entries.get_mut(extension_name).ok_or_else(|| {
                    ResolveExtensionsError::UnknownCliOverride(extension_name.clone())
                })?;
                entry.enable = true;
            }
            ExtensionCliOverride::Disable(extension_name) => {
                let entry = entries.get_mut(extension_name).ok_or_else(|| {
                    ResolveExtensionsError::UnknownCliOverride(extension_name.clone())
                })?;
                entry.enable = false;
            }
            ExtensionCliOverride::EnableAll => {
                for (name, entry) in entries.iter_mut() {
                    if name == TEST_DUMMY_EXTENSION_NAME {
                        continue;
                    }
                    entry.enable = true;
                }
            }
            ExtensionCliOverride::DisableAll => {
                for entry in entries.values_mut() {
                    entry.enable = false;
                }
            }
        }
    }

    Ok(entries)
}

fn resolved_extension_entries(
    order: Vec<String>,
    mut entries: HashMap<String, ResolvedExtension>,
    settings: &HarnessSettings,
) -> Result<ResolvedExtensions, ResolveExtensionsError> {
    let mut extensions = Vec::new();
    let mut diagnostics = Vec::new();
    for name in order {
        let entry = entries.remove(&name).expect("seeded above");
        if !entry.enable {
            continue;
        }
        match entry.into_enabled_extension_config(name.clone(), settings)? {
            Some(extension) => extensions.push(extension),
            None => push_optional_empty_command_diagnostic(name, &mut diagnostics),
        }
    }
    Ok(ResolvedExtensions {
        extensions,
        diagnostics,
    })
}

fn split_extension_argv(argv: Vec<String>) -> Option<(String, Vec<String>)> {
    let (program, args) = argv.split_first()?;
    Some((program.clone(), args.to_vec()))
}

fn current_tau_executable() -> String {
    std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "tau".to_owned())
}

fn push_optional_empty_command_diagnostic(
    name: String,
    diagnostics: &mut Vec<ExtensionStartupDiagnostic>,
) {
    tracing::warn!(
        target: "tau_harness::startup",
        extension = %name,
        "optional extension did not initialize: resolved command is empty"
    );
    diagnostics.push(ExtensionStartupDiagnostic {
        extension: name.clone(),
        message: format!(
            "optional extension `{name}` was skipped: its resolved command is empty. \
             Set `extensions.{name}.command` to an executable, configure a Tau subcommand suffix, \
             or disable the extension"
        ),
        kind: ExtensionStartupDiagnosticKind::OptionalSkip,
    });
}

/// Merge an arbitrary extension-owned JSON value from lower to higher
/// precedence.
///
/// Objects merge recursively. Arrays, scalars, nested nulls, and type
/// mismatches replace the lower-precedence value. Top-level `config: null`
/// remains represented as an absent [`ExtensionEntry::config`] before this
/// function is called, preserving its existing no-op behavior.
fn merge_json(base: serde_json::Value, over: serde_json::Value) -> serde_json::Value {
    match (base, over) {
        (serde_json::Value::Object(mut b), serde_json::Value::Object(o)) => {
            for (k, v) in o {
                if let Some(base_value) = b.remove(&k) {
                    b.insert(k, merge_json(base_value, v));
                } else {
                    b.insert(k, v);
                }
            }
            serde_json::Value::Object(b)
        }
        (_, over) => over,
    }
}

pub const ROLE_CLI_OVERRIDES_ENV: &str = "TAU_ROLE_CLI_OVERRIDES";
pub const EXTENSION_CLI_OVERRIDES_ENV: &str = "TAU_EXTENSION_CLI_OVERRIDES";
pub const HARNESS_CONFIG_CLI_OVERRIDES_ENV: &str = "TAU_HARNESS_CONFIG_OVERRIDES";
pub const STARTUP_ROLE_ENV: &str = "TAU_STARTUP_ROLE";

/// Load and normalize one complete effective settings snapshot under normal
/// startup environment and CLI transport policy.
pub(crate) fn load_harness_settings(
    dirs: &tau_config::settings::TauDirs,
    config_file: Option<&std::path::Path>,
) -> Result<HarnessSettings, Box<dyn std::error::Error>> {
    let role_overrides = role_cli_overrides_from_env()?;
    let harness_config_overrides = harness_config_overrides_from_env()?;
    let profile_selection = if config_file.is_none() {
        tau_config::settings::selected_profile_in(dirs, None)?
    } else {
        None
    };
    load_harness_settings_with_overrides(
        dirs,
        config_file.map_or(
            HarnessConfigSource::Discovered(profile_selection.as_ref()),
            HarnessConfigSource::File,
        ),
        &role_overrides,
        &harness_config_overrides,
        true,
    )
    .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
}

/// Load harness settings without consulting any startup environment transport.
///
/// This preserves config-file loading for hermetic daemon fixtures while
/// excluding role, harness-config, and startup-role overrides.
pub(crate) fn load_harness_settings_without_environment(
    dirs: &tau_config::settings::TauDirs,
) -> Result<HarnessSettings, tau_config::settings::SettingsError> {
    let profile_selection = tau_config::settings::default_profile_in(dirs)?
        .map(ProfileSelection::try_from)
        .transpose()?;
    load_harness_settings_with_overrides(
        dirs,
        HarnessConfigSource::Discovered(profile_selection.as_ref()),
        &[],
        &[],
        false,
    )
}

fn load_harness_settings_with_overrides(
    dirs: &tau_config::settings::TauDirs,
    source: HarnessConfigSource<'_>,
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
    apply_startup_environment: bool,
) -> Result<HarnessSettings, tau_config::settings::SettingsError> {
    if let HarnessConfigSource::Discovered(Some(selection)) = source {
        validate_profile_extension_targets(dirs, selection)?;
    }
    let settings = tau_config::settings::load_harness_settings_with_source_and_cli_overrides_in(
        dirs,
        source,
        role_overrides,
        harness_config_overrides,
    )?;
    Ok(if apply_startup_environment {
        apply_startup_role_override(settings)
    } else {
        settings
    })
}

/// Rejects profile extension typos before their enablement patches enter
/// config.
fn validate_profile_extension_targets(
    dirs: &tau_config::settings::TauDirs,
    selection: &tau_config::settings::ProfileSelection,
) -> Result<(), tau_config::settings::SettingsError> {
    let mut known_names = tau_config::settings::base_harness_extension_names_in(dirs)?;
    known_names.extend(
        builtin_extensions()
            .into_iter()
            .map(|extension| extension.name),
    );
    for profile in selection.names() {
        for extension in tau_config::settings::profile_extension_names_in(dirs, profile)? {
            if !known_names.contains(&extension) {
                return Err(SettingsError::UnknownProfileExtension {
                    profile: profile.clone(),
                    extension,
                });
            }
        }
    }
    Ok(())
}

fn apply_startup_role_override(mut settings: HarnessSettings) -> HarnessSettings {
    if let Ok(role) = std::env::var(STARTUP_ROLE_ENV)
        && !role.is_empty()
    {
        settings.startup_role = Some(role);
    }
    settings
}

fn role_cli_overrides_from_env() -> Result<Vec<RoleCliOverride>, Box<dyn std::error::Error>> {
    parse_startup_override_transport(
        ROLE_CLI_OVERRIDES_ENV,
        std::env::var_os(ROLE_CLI_OVERRIDES_ENV),
    )
}

fn harness_config_overrides_from_env()
-> Result<Vec<HarnessConfigCliOverride>, Box<dyn std::error::Error>> {
    harness_config_overrides_from_sources(
        std::env::var_os(HARNESS_CONFIG_CLI_OVERRIDES_ENV),
        tau_config::settings::ModelReferenceAliasSources {
            provider_environment: std::env::var_os(tau_config::settings::TAU_PROVIDER_ALIASES_ENV),
            model_environment: std::env::var_os(tau_config::settings::TAU_MODEL_ALIASES_ENV),
            ..Default::default()
        },
    )
}

/// Combines private generic transport with public aliases in their required
/// precedence order for direct harness-component execution.
fn harness_config_overrides_from_sources(
    private_overrides: Option<std::ffi::OsString>,
    alias_sources: tau_config::settings::ModelReferenceAliasSources<'_>,
) -> Result<Vec<HarnessConfigCliOverride>, Box<dyn std::error::Error>> {
    let mut overrides =
        parse_startup_override_transport(HARNESS_CONFIG_CLI_OVERRIDES_ENV, private_overrides)?;
    overrides.extend(tau_config::settings::model_reference_alias_config_overrides(alias_sources)?);
    Ok(overrides)
}

/// Parse one harness-owned JSON startup transport without treating malformed
/// or non-Unicode values as an absent override.
fn parse_startup_override_transport<T>(
    variable: &'static str,
    value: Option<std::ffi::OsString>,
) -> Result<Vec<T>, Box<dyn std::error::Error>>
where
    T: serde::de::DeserializeOwned,
{
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let value = value
        .into_string()
        .map_err(|_| format!("{variable} internal transport must be valid UTF-8 JSON"))?;
    serde_json::from_str(&value)
        .map_err(|error| format!("malformed {variable} internal transport: {error}").into())
}

pub(crate) fn parse_extension_cli_overrides_transport(
    value: Option<std::ffi::OsString>,
) -> Result<Vec<ExtensionCliOverride>, Box<dyn std::error::Error>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let value = value.into_string().map_err(|_| {
        format!("{EXTENSION_CLI_OVERRIDES_ENV} internal transport must be valid UTF-8 JSON")
    })?;
    serde_json::from_str(&value).map_err(|error| {
        format!("malformed {EXTENSION_CLI_OVERRIDES_ENV} internal transport: {error}").into()
    })
}

/// The set of extension configurations the harness supplies by default.
///
/// Bundled entries omit `command`, causing Tau to use `[<current-exe>]` plus
/// their `["component", <name>]` suffix. Entries with an explicit command name
/// require that separate executable to be installed. Users can override
/// individual fields (or set `enable: false`) per entry in `harness.yaml`
/// under `extensions: { name: { … } }`.
///
/// The list itself lives in `config/built-in.extensions.json5` and is
/// embedded into the binary via `include_str!`; `built_in_extension_defs`
/// performs the parse step.
#[must_use]
pub fn builtin_extensions() -> Vec<BuiltinExtension> {
    let tau_binary = current_tau_executable();

    built_in_extension_defs()
        .iter()
        .map(|def| BuiltinExtension {
            name: def.name.clone(),
            prefix: def.prefix.clone().unwrap_or_default(),
            command: def
                .command
                .clone()
                .unwrap_or_else(|| vec![tau_binary.clone()]),
            suffix: def.suffix.clone().unwrap_or_default(),
            role: def.role.clone(),
            cwd: def.cwd.clone(),
            enable: def.enable,
            require: def.require,
            startup_timeout: Duration::from_secs(def.startup_timeout_seconds),
            config: def.config.clone(),
            secrets: def.secrets.clone().unwrap_or_default(),
        })
        .collect()
}

const BUILT_IN_EXTENSIONS_JSON5: &str = include_str!("../config/built-in.extensions.json5");

/// Wire schema for one entry in `built-in.extensions.json5`. `command`
/// is optional — when omitted, [`builtin_extensions`] substitutes
/// `[<current-exe>]` so the built-in runs the tau binary itself.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BuiltInExtensionDef {
    pub name: String,
    #[serde(default)]
    pub prefix: Option<Vec<String>>,
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub suffix: Option<Vec<String>>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    pub enable: bool,
    #[serde(default = "default_true")]
    pub require: bool,
    /// Initial readiness deadline in seconds, defaulting to Tau's general
    /// extension startup budget.
    #[serde(default = "default_extension_startup_timeout_seconds")]
    pub startup_timeout_seconds: u64,
    pub config: serde_json::Value,
    #[serde(default)]
    pub secrets: Option<BTreeMap<String, ExtensionSecretEntry>>,
}

fn default_true() -> bool {
    true
}

/// Default initial readiness deadline for ordinary extensions.
pub const DEFAULT_EXTENSION_STARTUP_TIMEOUT_SECONDS: u64 = 2;

fn default_extension_startup_timeout_seconds() -> u64 {
    DEFAULT_EXTENSION_STARTUP_TIMEOUT_SECONDS
}

pub(crate) fn built_in_extension_defs() -> &'static [BuiltInExtensionDef] {
    static B: std::sync::LazyLock<Vec<BuiltInExtensionDef>> = path_std_sync::LazyLock::new(|| {
        json5::from_str(BUILT_IN_EXTENSIONS_JSON5).unwrap_or_else(|err| {
            panic!(
                "tau ships with malformed built-in.extensions.json5: {err}\n\
                 this is a bug; please report it"
            )
        })
    });
    &B
}

#[must_use]
pub(crate) fn default_config() -> Config {
    // `resolve_extensions` is fallible only for enabled required entries with
    // invalid command slots. The built-in settings have no user entries or
    // overrides, and the hard-coded `builtin_extensions()` list resolves to
    // non-empty commands, so the failure path is unreachable.
    let harness_settings = HarnessSettings::built_in();
    let extensions = match resolve_extensions(&harness_settings, builtin_extensions()) {
        Ok(extensions) => extensions,
        Err(err) => unreachable!("built-in extensions resolve cleanly: {err}"),
    };

    Config {
        extensions: extensions
            .into_iter()
            .map(|extension| (extension.name.clone(), extension))
            .collect(),
        extension_startup_diagnostics: Vec::new(),
        harness_settings,
        explicit_harness_config: false,
    }
}

pub fn validate_cli_overrides(
    role_overrides: &[RoleCliOverride],
    extension_overrides: &[ExtensionCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = tau_config::settings::selected_profile(None)?;
    validate_cli_overrides_with_source(
        HarnessConfigSource::Discovered(profile.as_ref()),
        role_overrides,
        extension_overrides,
        harness_config_overrides,
    )
}

/// Validates CLI overrides against the selected configuration source.
pub fn validate_cli_overrides_with_source(
    source: HarnessConfigSource<'_>,
    role_overrides: &[RoleCliOverride],
    extension_overrides: &[ExtensionCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<(), Box<dyn std::error::Error>> {
    let dirs = path_tau_config_settings::TauDirs::default();
    let settings = load_settings_for_cli_overrides_in(
        &dirs,
        source,
        role_overrides,
        harness_config_overrides,
    )?;
    resolve_extensions_with_cli_overrides(&settings, builtin_extensions(), extension_overrides)?;
    Ok(())
}

/// Validates public environment extension enables followed by ordered CLI
/// extension overrides against the effective configured extension table.
pub fn validate_extension_environment_and_cli_overrides(
    environment_names: &[String],
    cli_overrides: &[ExtensionCliOverride],
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<(), Box<dyn std::error::Error>> {
    let profile = tau_config::settings::selected_profile(None)?;
    validate_extension_environment_and_cli_overrides_with_source(
        HarnessConfigSource::Discovered(profile.as_ref()),
        environment_names,
        cli_overrides,
        role_overrides,
        harness_config_overrides,
    )
}

/// Validates extension environment and CLI overrides against the selected
/// configuration source.
pub fn validate_extension_environment_and_cli_overrides_with_source(
    source: HarnessConfigSource<'_>,
    environment_names: &[String],
    cli_overrides: &[ExtensionCliOverride],
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<(), Box<dyn std::error::Error>> {
    let dirs = path_tau_config_settings::TauDirs::default();
    let settings = load_settings_for_cli_overrides_in(
        &dirs,
        source,
        role_overrides,
        harness_config_overrides,
    )?;
    resolve_extensions_with_environment_and_cli_overrides(
        &settings,
        builtin_extensions(),
        environment_names,
        cli_overrides,
    )?;
    Ok(())
}

fn load_settings_for_cli_overrides_in(
    dirs: &tau_config::settings::TauDirs,
    source: HarnessConfigSource<'_>,
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<HarnessSettings, Box<dyn std::error::Error>> {
    load_harness_settings_with_overrides(
        dirs,
        source,
        role_overrides,
        harness_config_overrides,
        true,
    )
    .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
}

pub(crate) fn resolve_config(
    _explicit_path: Option<&std::path::Path>,
) -> Result<Config, Box<dyn std::error::Error>> {
    let dirs = path_tau_config_settings::TauDirs::default();
    resolve_config_in(&dirs)
}

pub(crate) fn resolve_config_with_extension_cli_overrides(
    config_file: Option<&std::path::Path>,
    extension_overrides: &[ExtensionCliOverride],
) -> Result<Config, Box<dyn std::error::Error>> {
    let dirs = path_tau_config_settings::TauDirs::default();
    resolve_config_in_with_extension_cli_overrides(&dirs, config_file, extension_overrides)
}

/// Resolves the complete effective configuration for a foreground CLI launch.
pub(crate) fn resolve_config_with_cli_overrides(
    source: HarnessConfigSource<'_>,
    startup_role: Option<&str>,
    environment_extension_names: &[String],
    extension_overrides: &[ExtensionCliOverride],
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
) -> Result<Config, Box<dyn std::error::Error>> {
    let dirs = path_tau_config_settings::TauDirs::default();
    resolve_config_with_cli_overrides_in(
        &dirs,
        source,
        startup_role,
        environment_extension_names,
        extension_overrides,
        role_overrides,
        harness_config_overrides,
        std::env::var_os(tau_config::settings::TAU_EXTENSION_TAU_STATE_ACCESS_ENV),
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_config_with_cli_overrides_in(
    dirs: &path_tau_config_settings::TauDirs,
    source: HarnessConfigSource<'_>,
    startup_role: Option<&str>,
    environment_extension_names: &[String],
    extension_overrides: &[ExtensionCliOverride],
    role_overrides: &[RoleCliOverride],
    harness_config_overrides: &[HarnessConfigCliOverride],
    tau_state_access_environment: Option<std::ffi::OsString>,
) -> Result<Config, Box<dyn std::error::Error>> {
    let mut settings =
        load_settings_for_cli_overrides_in(dirs, source, role_overrides, harness_config_overrides)?;
    if let Some(role) = startup_role.filter(|role| !role.is_empty()) {
        settings.startup_role = Some(role.to_owned());
    }
    let resolved_extensions = resolve_extensions_with_environment_and_cli_overrides(
        &settings,
        builtin_extensions(),
        environment_extension_names,
        extension_overrides,
    )?;
    let mut resolved_extensions = resolved_extensions;
    let tau_state_access_force =
        tau_config::settings::parse_tau_state_access_env(tau_state_access_environment)?;
    apply_tau_state_access_force(&mut resolved_extensions, tau_state_access_force);
    Ok(config_from_resolved_extensions(
        resolved_extensions,
        settings,
        matches!(source, HarnessConfigSource::File(_)),
    ))
}

pub(crate) fn resolve_config_in(
    dirs: &tau_config::settings::TauDirs,
) -> Result<Config, Box<dyn std::error::Error>> {
    resolve_config_in_with_extension_cli_overrides(dirs, None, &[])
}

/// Resolve one explicit directory layout without process-environment startup
/// transports. Deterministic embedded and daemon callers use this to prevent
/// ambient CLI compatibility variables from altering generated configuration.
pub(crate) fn resolve_config_in_without_environment(
    dirs: &tau_config::settings::TauDirs,
) -> Result<Config, Box<dyn std::error::Error>> {
    let settings = load_harness_settings_without_environment(dirs)?;
    let resolved_extensions = resolve_extensions_with_environment_and_cli_overrides(
        &settings,
        builtin_extensions(),
        &[],
        &[],
    )?;
    Ok(config_from_resolved_extensions(
        resolved_extensions,
        settings,
        false,
    ))
}

fn resolve_config_in_with_extension_cli_overrides(
    dirs: &tau_config::settings::TauDirs,
    config_file: Option<&std::path::Path>,
    extension_overrides: &[ExtensionCliOverride],
) -> Result<Config, Box<dyn std::error::Error>> {
    // Extensions live in `harness.yaml` under `extensions: { ... }`.
    let settings = load_harness_settings(dirs, config_file)?;
    let environment_names = tau_config::settings::parse_enable_extensions_env(std::env::var_os(
        tau_config::settings::TAU_ENABLE_EXTENSIONS_ENV,
    ))?;
    let resolved_extensions = resolve_extensions_with_environment_and_cli_overrides(
        &settings,
        builtin_extensions(),
        &environment_names,
        extension_overrides,
    )?;
    let mut resolved_extensions = resolved_extensions;
    let tau_state_access_force = tau_config::settings::parse_tau_state_access_env(
        std::env::var_os(tau_config::settings::TAU_EXTENSION_TAU_STATE_ACCESS_ENV),
    )?;
    apply_tau_state_access_force(&mut resolved_extensions, tau_state_access_force);
    Ok(config_from_resolved_extensions(
        resolved_extensions,
        settings,
        config_file.is_some(),
    ))
}

/// Apply the emergency process-wide state-access override after configuration
/// resolution.
fn apply_tau_state_access_force(
    resolved_extensions: &mut ResolvedExtensions,
    tau_state_access_force: Option<path_tau_config_settings::TauStateAccess>,
) {
    if let Some(tau_state_access) = tau_state_access_force {
        for extension in &mut resolved_extensions.extensions {
            extension.tau_state_access = tau_state_access;
        }
    }
}

fn config_from_resolved_extensions(
    resolved_extensions: ResolvedExtensions,
    harness_settings: HarnessSettings,
    explicit_harness_config: bool,
) -> Config {
    Config {
        extensions: resolved_extensions
            .extensions
            .into_iter()
            .map(|extension| (extension.name.clone(), extension))
            .collect(),
        extension_startup_diagnostics: resolved_extensions
            .diagnostics
            .into_iter()
            .map(|diagnostic| ExtensionStartupDiagnostic {
                extension: diagnostic.extension,
                message: diagnostic.message,
                kind: ExtensionStartupDiagnosticKind::OptionalSkip,
            })
            .collect(),
        harness_settings,
        explicit_harness_config,
    }
}

#[cfg(test)]
mod tests;
