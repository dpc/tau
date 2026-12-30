//! Shared isolated process fixtures for Tau CLI integration tests.

#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

const UNIX_SOCKET_PATH_BYTES: usize = 107;
const SESSION_SOCKET_SUFFIX_BYTES: usize = 1 + 3 + 1 + 9 + 1 + 7 + 1 + 64 + 5;

/// Creates a private runtime root whose longest fixed-session socket path fits
/// Linux `sockaddr_un::sun_path`.
pub fn bounded_runtime_tempdir() -> tempfile::TempDir {
    let configured = tempfile::env::temp_dir();
    for parent in [
        Path::new("/tmp"),
        Path::new("/dev/shm"),
        configured.parent().unwrap_or(configured.as_path()),
    ] {
        if let Ok(tempdir) = tempfile::Builder::new()
            .prefix("")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)
            && tempdir.path().as_os_str().as_encoded_bytes().len() + SESSION_SOCKET_SUFFIX_BYTES
                <= UNIX_SOCKET_PATH_BYTES
        {
            return tempdir;
        }
    }
    panic!("no writable temporary parent yields a bounded Tau runtime socket path");
}

/// Owns the home and short runtime root shared by a test's Tau commands.
pub struct IsolatedTau {
    /// Home, working directory and persistent XDG roots.
    home: tempfile::TempDir,
    /// Private runtime root, kept alive until the fixture is dropped.
    runtime: tempfile::TempDir,
}

impl IsolatedTau {
    /// Creates a fixture with a home in the configured temporary directory.
    pub fn new() -> Self {
        Self::with_home(tempfile::tempdir().expect("create isolated Tau home"))
    }

    /// Takes ownership of a home allocated by the test.
    pub fn with_home(home: tempfile::TempDir) -> Self {
        Self {
            home,
            runtime: bounded_runtime_tempdir(),
        }
    }

    /// Returns the test's home directory.
    pub fn path(&self) -> &Path {
        self.home.path()
    }

    /// Returns the XDG runtime directory shared by this fixture's commands.
    pub fn runtime_path(&self) -> &Path {
        self.runtime.path()
    }

    /// Creates a command using this fixture's home, runtime and working
    /// directory.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        isolated_tau_command_with_runtime(program, self.path(), self.runtime_path())
    }
}

/// Creates an isolated Tau command with a caller-owned private runtime root.
///
/// Starting from an empty environment keeps unrelated Tau profile,
/// CLI-transport, and secret inputs out of subprocess startup.
pub fn isolated_tau_command_with_runtime(
    program: impl AsRef<OsStr>,
    root: &Path,
    runtime: &Path,
) -> Command {
    let work = root.join("work");
    let config = root.join(".config");
    let state = root.join(".state");
    let cache = root.join(".cache");
    let data = root.join(".data");
    for path in [&work, &config, &state, &cache, &data] {
        std::fs::create_dir_all(path).expect("create isolated Tau process root");
    }

    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(tau_test_support::llvm_profile_environment())
        .current_dir(work)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_STATE_HOME", state)
        .env("XDG_CACHE_HOME", cache)
        .env("XDG_DATA_HOME", data)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("LANG", "C.UTF-8")
        .env("TERM", "xterm-256color");
    command
}
