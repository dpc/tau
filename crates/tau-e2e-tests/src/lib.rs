//! Fixtures for deterministic multiprocess tests.
//!
//! [`DeterministicFixture`] is always-on, uses only exact test subprocesses and
//! synthetic inputs below a private root, and ignores ambient Tau startup
//! overrides. [`ProviderBuiltinFixture`] is a separate hermetic family
//! that runs the exact production provider binary through closed loopback retry
//! and Qwen compatibility scripts. The opt-in live image oracle lives in
//! `tests/image_fidelity.rs`.

use std::io as path_std_io;

pub mod context_presentation;
mod deterministic_fixture;
mod durable_session_snapshot;
mod durable_snapshot;
pub mod fake_provider;
mod provider_builtin_fixture;
pub mod scenario;

use std::path::Path;

pub use deterministic_fixture::DeterministicFixture;
#[cfg(feature = "codemode-integration-tests")]
pub use deterministic_fixture::register_codemode_workers;
pub use durable_session_snapshot::DurableSessionSnapshot;
pub use durable_snapshot::DurableSnapshot;
pub use provider_builtin_fixture::{
    CapturedChatRequest, PROVIDER_BUILTIN_SESSION, ProviderBuiltinFixture,
};
pub use scenario::{
    AgentWatchResultExpectationV2, CANONICAL_OPAQUE_COMPACTION_JSON, FAKE_MODEL_ID,
    InitialStatusOutcome, ScenarioActionV2, ScenarioLaneV2, ScenarioTurnV1, ScenarioV1, ScenarioV2,
    StatusOutputOrder, StatusTerminalPhase, WatchNotificationV2,
};
use tempfile::TempDir;

const UNIX_SOCKET_PATH_BYTES: usize = 107;
const SESSION_SOCKET_SUFFIX_BYTES: usize = 1 + 3 + 1 + 9 + 1 + 7 + 1 + 64 + 5;

/// Creates a private runtime root whose longest fixed-session socket path fits
/// Linux `sockaddr_un::sun_path`.
///
/// Nix may place `TMPDIR` below a long `/build/.tmp-*` path. Prefer `/tmp`,
/// then try other short roots including the configured temporary directory,
/// and reject every candidate whose complete Tau socket path would be too long.
pub fn bounded_runtime_tempdir() -> Result<TempDir, path_std_io::Error> {
    let configured = tempfile::env::temp_dir();
    let parents = [
        Path::new("/tmp"),
        Path::new("/dev/shm"),
        configured.parent().unwrap_or(configured.as_path()),
        configured.as_path(),
    ];
    let mut last_error = None;
    for parent in parents {
        match tempfile::Builder::new().prefix("t").tempdir_in(parent) {
            Ok(tempdir)
                if tempdir.path().as_os_str().as_encoded_bytes().len()
                    + SESSION_SOCKET_SUFFIX_BYTES
                    <= UNIX_SOCKET_PATH_BYTES =>
            {
                return Ok(tempdir);
            }
            Ok(_) => {}
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidInput,
            "no writable temporary parent yields a bounded Tau runtime socket path",
        )
    }))
}

pub(crate) fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|ch| match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => ch,
            _ => '-',
        })
        .collect()
}
