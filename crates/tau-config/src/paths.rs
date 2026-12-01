//! Process-wide selection of Tau's private directory roots.

use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

/// Environment key for selecting a single harness configuration file.
pub const HARNESS_CONFIG_FILE_ENV: &str = "TAU_HARNESS_CONFIG_FILE";

/// An independently selectable Tau directory root.
#[derive(Clone, Copy)]
pub enum Directory {
    /// Layered configuration and portable provider profiles.
    Config,
    /// Durable session, extension, and application state.
    State,
    /// Disposable caches.
    Cache,
    /// Live harness discovery and sockets.
    Runtime,
}

impl Directory {
    /// All directory roots accepted by the Tau executable.
    pub const ALL: [Self; 4] = [Self::Config, Self::State, Self::Cache, Self::Runtime];

    /// Environment key for overriding this directory.
    #[must_use]
    pub const fn env(self) -> &'static str {
        match self {
            Self::Config => "TAU_HARNESS_CONFIG_DIR",
            Self::State => "TAU_HARNESS_STATE_DIR",
            Self::Cache => "TAU_HARNESS_CACHE_DIR",
            Self::Runtime => "TAU_HARNESS_RUNTIME_DIR",
        }
    }

    /// Returns the selected override, if any.
    #[must_use]
    pub fn override_path(self) -> Option<PathBuf> {
        match SELECTED.get() {
            Some(selected) => selected.directories[self as usize].clone(),
            None => environment_path(self.env()),
        }
    }

    /// Forwards this selection to a child that may run in a different
    /// directory.
    pub fn forward(self, child: &mut Command) {
        if let Some(path) = self.override_path() {
            child.env(self.env(), path);
        }
    }
}

struct PathOverrides {
    /// Directory selections in `Directory` order.
    directories: [Option<PathBuf>; Directory::ALL.len()],
    /// Single-file source selected by the executable's argument policy.
    harness_config_file: Option<PathBuf>,
}

static SELECTED: OnceLock<PathOverrides> = OnceLock::new();

/// Resolves CLI paths ahead of environment paths, freezing relative paths at
/// executable entry so all consumers share the same roots.
///
/// Embedded callers can use their existing explicit directory layouts without
/// initializing this process-wide CLI setting.
pub fn initialize(
    cli: impl Fn(Directory) -> Option<PathBuf>,
    harness_config_file: Option<PathBuf>,
) -> io::Result<()> {
    let mut directories: [Option<PathBuf>; Directory::ALL.len()] = Default::default();
    for directory in Directory::ALL {
        let path = cli(directory).or_else(|| environment_path(directory.env()));
        directories[directory as usize] = path.map(std::path::absolute).transpose()?;
    }
    SELECTED
        .set(PathOverrides {
            directories,
            harness_config_file: harness_config_file.map(std::path::absolute).transpose()?,
        })
        .map_err(|_| io::Error::other("Tau directory overrides already initialized"))
}

/// Returns the selected standalone harness configuration file, if any.
#[must_use]
pub fn harness_config_file() -> Option<PathBuf> {
    match SELECTED.get() {
        Some(selected) => selected.harness_config_file.clone(),
        None => environment_path(HARNESS_CONFIG_FILE_ENV),
    }
}

/// Reads a nonempty environment path without converting it to UTF-8.
#[must_use]
pub fn environment_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Returns Tau's cache root with its existing per-consumer fallback, if any.
#[must_use]
pub fn cache_dir(fallback: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    Directory::Cache.override_path().or_else(|| {
        dirs::cache_dir()
            .or_else(fallback)
            .map(|dir| dir.join("tau"))
    })
}
