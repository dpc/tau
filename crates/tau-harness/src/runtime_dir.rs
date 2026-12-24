//! Session-keyed daemon runtime claims and socket discovery.
//!
//! One daemon incarnation owns one lifetime `flock` under
//! `<runtime>/tau/harnesses/claims/` and one reserved Unix socket under
//! `<runtime>/tau/harnesses/sockets/`. The validated session identity, never a
//! PID or process-generation token, is the routing authority.

#[cfg(test)]
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
    PermissionsExt as _, symlink,
};
use std::os::unix::net::SocketAddr;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use std::{error, fmt};

use serde::{Deserialize, Serialize};
#[cfg(test)]
use tau_config::inter_session_policy::InterSessionPolicy;
use tau_config::paths::Directory;

use crate::harness::peer_access::Access;

#[cfg(test)]
mod tests;

const HARNESSES_DIR: &str = "harnesses";
const CLAIMS_DIR: &str = "claims";
const SOCKETS_DIR: &str = "sockets";
const CLAIM_EXTENSION: &str = "lock";
const SOCKET_EXTENSION: &str = "sock";
const CLAIM_VERSION: u32 = 1;
const MIN_PREFIX: usize = 4;
const MAX_PREFIX: usize = 64;
const MAX_CLAIM_BYTES: u64 = 16 * 1024;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const CLAIM_PUBLICATION_GRACE: Duration = Duration::from_millis(100);
const CLAIM_READ_RETRY_DELAY: Duration = Duration::from_millis(5);
const MESSAGE_DELIVERY_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MESSAGE_DELIVERY_CANCELLATION_POLL_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_DIRECTORY_ENTRIES: usize = 4_096;
const MAX_DISCOVERY_CALLS: usize = 8;
const MAX_DISCOVERY_PROBES: usize = 8;
const MAX_TARGET_CAPTURE_JOBS: usize = 64;

/// Filesystem operation context retained around one runtime-path I/O failure.
#[derive(Debug)]
struct RuntimePathIoError {
    /// Operation that failed.
    operation: &'static str,
    /// Runtime path involved in the operation.
    path: PathBuf,
    /// Underlying operating-system error.
    source: io::Error,
}

impl fmt::Display for RuntimePathIoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "failed to {} `{}`: {}",
            self.operation,
            self.path.display(),
            self.source
        )
    }
}

impl error::Error for RuntimePathIoError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        Some(&self.source)
    }
}

fn runtime_path_io_error(operation: &'static str, path: &Path, source: io::Error) -> io::Error {
    io::Error::new(
        source.kind(),
        RuntimePathIoError {
            operation,
            path: path.to_path_buf(),
            source,
        },
    )
}

/// Maximum number of sessions returned by one peer-discovery request.
pub const SESSION_DISCOVERY_MAX_RESULTS: usize = 50;

static ACTIVE_DISCOVERY_CALLS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_TARGET_CAPTURE_JOBS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static ACTIVE_DISCOVERY_WORKERS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static TEST_DISCOVERY_SCAN_DELAY: LazyLock<Mutex<Option<(PathBuf, u64)>>> =
    LazyLock::new(|| Mutex::new(None));
#[cfg(test)]
static TEST_CANCEL_AFTER_CLAIM_READ: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
type TestClaimReadRetryBarriers = Arc<(std::sync::Barrier, std::sync::Barrier)>;
#[cfg(test)]
static TEST_CLAIM_READ_RETRY_BARRIERS: LazyLock<Mutex<Option<TestClaimReadRetryBarriers>>> =
    LazyLock::new(|| Mutex::new(None));
#[cfg(test)]
static TEST_TARGET_CAPTURE_DELAY_MS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static TEST_TARGET_CAPTURE_DELAY_STARTED: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static TEST_DISCOVERY_SERIAL: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// One authoritative running session reported by its admitted daemon.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunningSession {
    /// Immutable session identity owned by the daemon.
    pub session_id: tau_proto::SessionId,
    /// Canonical project root captured at daemon startup.
    pub project_root: PathBuf,
}

/// Verified responders plus the number of contended claims omitted from an
/// explicitly tolerant runtime listing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunningSessionSnapshot {
    /// Exact-admitted running sessions.
    pub sessions: Vec<RunningSession>,
    /// Contended claims that did not complete compatible exact admission.
    pub incomplete_claims: usize,
}

/// Non-queued admission for one top-level peer-discovery call.
#[derive(Clone)]
pub(crate) struct DiscoveryCallPermit {
    /// Shared lease retains the charged slot through the call.
    _lease: Arc<DiscoveryCallLease>,
}

struct DiscoveryCallLease;

/// Process-wide admission retained by a detached target-capture
/// helper until its filesystem operation actually terminates.
struct TargetCapturePermit;

impl TargetCapturePermit {
    fn try_acquire() -> Option<Self> {
        #[allow(deprecated, reason = "workspace MSRV predates AtomicUsize::try_update")]
        ACTIVE_TARGET_CAPTURE_JOBS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_TARGET_CAPTURE_JOBS).then_some(active + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for TargetCapturePermit {
    fn drop(&mut self) {
        ACTIVE_TARGET_CAPTURE_JOBS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Waits briefly in an already-admitted peer worker for local lookup capacity.
/// Only retries the permit acquisition, never the work it admits.
pub(crate) fn wait_for_lookup_capacity<T>(
    deadline: Instant,
    cancelled: &AtomicBool,
    mut try_acquire: impl FnMut() -> Option<T>,
) -> Option<T> {
    let mut delays = [25, 50, 100].into_iter().map(Duration::from_millis);
    loop {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return None;
        }
        if let Some(permit) = try_acquire() {
            return Some(permit);
        }
        let delay = delays.next()?;
        // Cancellation is a flag here. Check it throughout longer backoffs.
        let wake = (Instant::now() + delay).min(deadline);
        loop {
            if cancelled.load(Ordering::Acquire) {
                return None;
            }
            let remaining = wake.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }
}

impl DiscoveryCallPermit {
    /// Acquires one process-wide discovery slot or rejects immediately.
    pub(crate) fn try_acquire() -> Option<Self> {
        #[allow(deprecated, reason = "workspace MSRV predates AtomicUsize::try_update")]
        ACTIVE_DISCOVERY_CALLS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_DISCOVERY_CALLS).then_some(active + 1)
            })
            .ok()
            .map(|_| Self {
                _lease: Arc::new(DiscoveryCallLease),
            })
    }
}

impl Drop for DiscoveryCallLease {
    fn drop(&mut self) {
        ACTIVE_DISCOVERY_CALLS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One redacted live peer session returned by bounded discovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerSession {
    /// Exact session routing key.
    pub session_id: String,
    /// Basename-only project label.
    pub project_label: Option<String>,
    /// Whether this is the caller's own session.
    pub current: bool,
}

/// Complete bounded peer-session snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerSessionSnapshot {
    /// Deterministically session-id-sorted matching sessions.
    pub sessions: Vec<PeerSession>,
    /// Whether the caller's result limit omitted additional matches.
    pub truncated: bool,
    /// Whether discovery could not prove a complete runtime snapshot.
    pub scan_truncated: bool,
}

/// Error returned when exact session resolution cannot determine availability.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FindHarnessForSessionError {
    /// The claim is contended but its exact responder cannot be admitted.
    Incomplete {
        /// Requested immutable session identity.
        session_id: String,
    },
}

impl std::fmt::Display for FindHarnessForSessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incomplete { session_id } => write!(
                formatter,
                "runtime claim for session `{session_id}` is owned but not responding exactly"
            ),
        }
    }
}

impl std::error::Error for FindHarnessForSessionError {}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ClaimRecord {
    /// Runtime-claim schema version.
    version: u32,
    /// Exact session identity protected by the held lock.
    session_id: tau_proto::SessionId,
    /// Canonical startup project root.
    project_root: PathBuf,
    /// Hex digits of the session key reserved for the socket.
    socket_prefix_len: usize,
    /// Whether the daemon accepts inter-harness peer traffic.
    peer_entrypoint: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClaimScanFailure {
    /// The shared discovery deadline expired before traversal completed.
    DeadlineExpired,
    /// Opening the claims directory failed with this I/O category.
    ReadDirectory(io::ErrorKind),
    /// Reading one directory entry failed with this I/O category.
    ReadEntry(io::ErrorKind),
    /// Raw directory traversal exceeded its fixed entry budget.
    EntryLimitExceeded,
    /// Opening one claim file failed with this I/O category.
    OpenClaim(io::ErrorKind),
    /// Validating one claim file's metadata failed with this I/O category.
    ValidateClaim(io::ErrorKind),
    /// Testing one claim file's ownership lock failed with this I/O category.
    LockClaim(io::ErrorKind),
    /// Reading one contended claim failed before decode retries were
    /// applicable.
    ReadClaim(ClaimReadFailure),
    /// Decoding remained invalid after the bounded initial-publication grace.
    DecodeAfterPublicationGrace(ClaimReadFailure),
    /// A contended claim's record did not match its deterministic filename.
    ClaimKeyMismatch,
    /// More than one contended claim asserted the same session identity.
    DuplicateSessionId,
    /// The isolated scan worker stopped before reporting a result.
    WorkerStopped,
}

impl std::fmt::Display for ClaimScanFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeadlineExpired => formatter.write_str("claim scan deadline expired"),
            Self::ReadDirectory(kind) => {
                write!(formatter, "could not read claims directory ({kind})")
            }
            Self::ReadEntry(kind) => {
                write!(
                    formatter,
                    "could not enumerate a claims directory entry ({kind})"
                )
            }
            Self::EntryLimitExceeded => {
                write!(
                    formatter,
                    "claims directory exceeded the {MAX_DIRECTORY_ENTRIES}-entry scan limit"
                )
            }
            Self::OpenClaim(kind) => write!(formatter, "could not open a claim file ({kind})"),
            Self::ValidateClaim(kind) => {
                write!(formatter, "claim file metadata validation failed ({kind})")
            }
            Self::LockClaim(kind) => {
                write!(formatter, "could not test a claim file lock ({kind})")
            }
            Self::ReadClaim(kind) => {
                write!(formatter, "claim record validation failed ({kind})")
            }
            Self::DecodeAfterPublicationGrace(kind) => {
                write!(
                    formatter,
                    "claim record remained invalid after publication grace ({kind})"
                )
            }
            Self::ClaimKeyMismatch => {
                formatter.write_str("claim record does not match its deterministic filename")
            }
            Self::DuplicateSessionId => {
                formatter.write_str("duplicate session identity in contended claim records")
            }
            Self::WorkerStopped => {
                formatter.write_str("claim scan worker stopped before reporting a result")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    /// Filesystem device number.
    device: u64,
    /// Filesystem inode number.
    inode: u64,
}

/// One permitted exact target bound to the socket pathname identity observed
/// after runtime admission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PermittedMessageTarget {
    /// Canonical project from the pinned claim.
    pub(crate) project_root: PathBuf,
    /// Exact immutable session identity.
    session_id: tau_proto::SessionId,
    /// Reserved socket stem.
    harness_path: PathBuf,
    /// Exact claim pathname used for local revalidation.
    claim_path: PathBuf,
    /// Device/inode identity of the admitted socket pathname.
    socket_identity: FileIdentity,
}

/// Result of an exact outbound target lookup that completed without an I/O
/// error.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum MessageTargetLookup {
    /// A live target admitted by the caller's policy.
    Found(PermittedMessageTarget),
    /// A filter may have hidden the target, or it changed after the live probe.
    Unavailable,
}

/// One discovery candidate bound to a stable claim and socket pathname.
#[derive(Clone, Debug, Eq, PartialEq)]
struct PeerDiscoveryTarget {
    /// Stable live claim record.
    record: ClaimRecord,
    /// Reserved socket stem.
    harness_path: PathBuf,
    /// Exact claim pathname used for local revalidation.
    claim_path: PathBuf,
    /// Device/inode identity of the candidate socket pathname.
    socket_identity: FileIdentity,
}

impl PermittedMessageTarget {
    /// Returns the reserved socket stem for connection.
    #[must_use]
    pub(crate) fn harness_path(&self) -> &Path {
        &self.harness_path
    }
}

impl FileIdentity {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// Lifetime runtime ownership for one immutable session daemon.
pub struct SessionClaim {
    /// Held exclusive lock; this field drops last.
    file: File,
    /// Device/inode identity of the locked claim.
    identity: FileIdentity,
    /// Exact claim pathname.
    claim_path: PathBuf,
    /// Reserved socket pathname.
    socket_path: PathBuf,
    /// Only a reservation inherited under the lifetime lock permits unlink.
    inherited: bool,
    /// Diagnostic record written only while the lock is held.
    record: ClaimRecord,
}

impl SessionClaim {
    /// Returns the reserved socket pathname protected by this claim.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Publishes bounded diagnostics after the exact responder is ready.
    pub fn publish(&mut self, peer_entrypoint: bool) -> io::Result<()> {
        self.record.peer_entrypoint = peer_entrypoint;
        let bytes = tau_proto::encode_message_to_vec(&self.record).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_CLAIM_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "runtime claim record is too large",
            ));
        }
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&bytes)?;
        self.file.flush()
    }

    // Only the full-key lock winner can inherit this reservation. Check all
    // bounded prefixes: a shorter name may have become free since a crash,
    // and a crash before publication may have left an empty claim.
    fn reserve_socket(&mut self) -> io::Result<()> {
        let dir = sockets_dir();
        let key = session_key(&self.record.session_id);
        if let Some((path, len)) = reserved_socket(&dir, &key) {
            self.inherited = true;
            self.socket_path = path;
            self.record.socket_prefix_len = len;
            return validate_socket_path(&self.socket_path);
        }
        for len in MIN_PREFIX..=MAX_PREFIX {
            let path = socket_path(&dir.join(&key[..len]));
            validate_socket_path(&path)?;
            match std::fs::symlink_metadata(&path) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            // The symlink is an atomic name reservation, never followed.
            match symlink(self.owner_target(), path.with_extension("owner")) {
                Ok(()) => {
                    self.socket_path = path;
                    self.record.socket_prefix_len = len;
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "all session socket prefixes are occupied",
        ))
    }

    fn owner_target(&self) -> PathBuf {
        Path::new("../claims").join(self.claim_path.file_name().expect("claim basename"))
    }

    fn owns_reservation(&self, path: &Path) -> bool {
        std::fs::read_link(path.with_extension("owner"))
            .is_ok_and(|target| target == self.owner_target())
    }

    /// Reclaims only the exact stale socket while holding the session lock.
    pub fn reclaim_stale_socket(&self) -> io::Result<()> {
        let metadata = match std::fs::symlink_metadata(&self.socket_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !self.inherited
            || !self.owns_reservation(&self.socket_path)
            || !metadata.file_type().is_socket()
            || metadata.uid() != current_euid()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to replace non-owned socket path `{}`",
                    self.socket_path.display()
                ),
            ));
        }
        std::fs::remove_file(&self.socket_path)
    }

    /// Retires the claim pathname while the lock is still held.
    pub fn retire(self) -> io::Result<()> {
        self.remove_owned_claim_path()
    }

    fn remove_owned_claim_path(&self) -> io::Result<()> {
        let metadata = match std::fs::symlink_metadata(&self.claim_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if FileIdentity::from_metadata(&metadata) == self.identity {
            if !self.socket_path.as_os_str().is_empty() && self.owns_reservation(&self.socket_path)
            {
                std::fs::remove_file(self.socket_path.with_extension("owner"))?;
            }
            std::fs::remove_file(&self.claim_path)?;
        }
        Ok(())
    }
}

impl Drop for SessionClaim {
    fn drop(&mut self) {
        let _ = self.remove_owned_claim_path();
    }
}

/// Returns the effective Tau runtime root for the calling thread.
#[must_use]
pub fn root_runtime_dir() -> PathBuf {
    runtime_root_selection().0
}

/// Keep UI alert sockets inside the runtime tree masked from extensions
/// whose runtime socket access is hidden.
pub(crate) fn ui_alerts_dir() -> PathBuf {
    harnesses_dir().join("ui-alerts")
}

/// Validate the shared private namespace before registering a live UI.
pub(crate) fn prepare_ui_alert_dir() -> io::Result<PathBuf> {
    prepare_harnesses_dir()?;
    let directory = ui_alerts_dir();
    ensure_private_runtime_dir(&directory, false)?;
    Ok(directory)
}

/// Returns the runtime root and whether the caller named that directory itself
/// rather than asking Tau to reserve its usual private child directory.
fn runtime_root_selection() -> (PathBuf, bool) {
    if let Some(dir) = runtime_dir_override() {
        return (dir.join("tau"), false);
    }
    if let Some(dir) = Directory::Runtime.override_path() {
        return (dir, true);
    }
    (
        runtime_root_from_xdg(std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)),
        false,
    )
}

fn runtime_root_from_xdg(xdg_runtime_dir: Option<PathBuf>) -> PathBuf {
    // Preserve dirs::runtime_dir's platform behavior for a child environment.
    xdg_runtime_dir
        .filter(|dir| !cfg!(any(target_os = "macos", target_os = "ios")) && dir.is_absolute())
        .map(|dir| dir.join("tau"))
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/tau-{}", current_euid())))
}

/// Claim a local sharing identity independently of the selected state and
/// runtime roots. A credential inode can change on every agenix activation.
pub(crate) fn claim_sharing_identity(public: &[u8; 32]) -> io::Result<File> {
    let root = runtime_root_from_xdg(None);
    #[cfg(test)]
    let root = std::env::var_os("TAU_TEST_IDENTITY_ROOT")
        .map(PathBuf::from)
        .unwrap_or(root);
    ensure_private_runtime_dir(&root, true)?;
    let path = root.join(format!("identity-{}.lock", blake3::hash(public).to_hex()));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    validate_claim_file(&file, &path)?;
    file.try_lock()?;
    Ok(file)
}

fn runtime_dir_override() -> Option<PathBuf> {
    RUNTIME_DIR_OVERRIDE.with(|dir| dir.borrow().clone())
}

/// Restores the calling thread's previous runtime-directory override.
pub(crate) struct RuntimeDirOverride {
    /// Previous override restored on drop.
    previous: Option<PathBuf>,
}

impl Drop for RuntimeDirOverride {
    fn drop(&mut self) {
        RUNTIME_DIR_OVERRIDE.with(|dir| *dir.borrow_mut() = self.previous.take());
    }
}

fn override_runtime_dir(path: &Path) -> RuntimeDirOverride {
    let previous = RUNTIME_DIR_OVERRIDE.with(|dir| dir.borrow_mut().replace(path.to_path_buf()));
    RuntimeDirOverride { previous }
}

/// Runs one embedded operation with an explicit thread-scoped runtime parent.
pub(crate) fn with_runtime_dir<T>(path: Option<&Path>, operation: impl FnOnce() -> T) -> T {
    let Some(path) = path else {
        return operation();
    };
    let _scope = override_runtime_dir(path);
    operation()
}

thread_local! {
    static RUNTIME_DIR_OVERRIDE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Returns the common private harness runtime directory.
#[must_use]
pub fn harnesses_dir() -> PathBuf {
    root_runtime_dir().join(HARNESSES_DIR)
}

fn claims_dir() -> PathBuf {
    harnesses_dir().join(CLAIMS_DIR)
}

fn sockets_dir() -> PathBuf {
    sockets_dir_in_runtime_root(&root_runtime_dir())
}

fn sockets_dir_in_runtime_root(root: &Path) -> PathBuf {
    root.join(HARNESSES_DIR).join(SOCKETS_DIR)
}

/// Creates and validates the private runtime directory hierarchy.
pub(crate) fn prepare_harnesses_dir() -> io::Result<PathBuf> {
    let (root, explicit) = runtime_root_selection();
    ensure_private_runtime_dir(&root, explicit)?;
    let harnesses = root.join(HARNESSES_DIR);
    ensure_private_runtime_dir(&harnesses, false)?;
    ensure_private_runtime_dir(&harnesses.join(CLAIMS_DIR), false)?;
    ensure_private_runtime_dir(&harnesses.join(SOCKETS_DIR), false)?;
    std::fs::canonicalize(&harnesses).map_err(|source| {
        runtime_path_io_error("canonicalize runtime directory", &harnesses, source)
    })
}

fn session_key(session_id: &tau_proto::SessionId) -> String {
    blake3::hash(session_id.as_str().as_bytes())
        .to_hex()
        .to_string()
}

fn claim_path(session_id: &tau_proto::SessionId) -> PathBuf {
    claims_dir()
        .join(session_key(session_id))
        .with_extension(CLAIM_EXTENSION)
}

impl ClaimRecord {
    fn stem(&self, dir: &Path) -> PathBuf {
        dir.join(&session_key(&self.session_id)[..self.socket_prefix_len])
    }
}

fn reserved_socket(dir: &Path, key: &str) -> Option<(PathBuf, usize)> {
    let owner = Path::new("../claims")
        .join(key)
        .with_extension(CLAIM_EXTENSION);
    (MIN_PREFIX..=MAX_PREFIX).find_map(|len| {
        let stem = dir.join(&key[..len]);
        std::fs::read_link(stem.with_extension("owner"))
            .is_ok_and(|target| target == owner)
            .then(|| (socket_path(&stem), len))
    })
}

/// Finds an owned daemon's reserved socket after initial stdio admission.
/// Stdio can be admitted before discovery publication. Socket clients still
/// require exact session admission; this locator never establishes liveness.
pub fn admitted_session_socket(session_id: &tau_proto::SessionId) -> io::Result<PathBuf> {
    reserved_socket(&sockets_dir(), &session_key(session_id))
        .map(|(path, _)| path)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "session socket reservation disappeared",
            )
        })
}

/// Returns the shortest candidate stem for preflight, before reservation.
#[must_use]
pub fn harness_path_for_session(session_id: &tau_proto::SessionId) -> PathBuf {
    sockets_dir().join(&session_key(session_id)[..MIN_PREFIX])
}

/// Returns the socket pathname for a session stem.
#[must_use]
pub fn socket_path(harness_path: &Path) -> PathBuf {
    harness_path.with_extension(SOCKET_EXTENSION)
}

/// Returns the session socket pathname for a child with the given
/// `XDG_RUNTIME_DIR`.
#[must_use]
pub fn session_socket_path_with_xdg(
    xdg_runtime_dir: PathBuf,
    session_id: &tau_proto::SessionId,
) -> PathBuf {
    let root = runtime_root_from_xdg(Some(xdg_runtime_dir));
    socket_path(&sockets_dir_in_runtime_root(&root).join(&session_key(session_id)[..MIN_PREFIX]))
}

/// Acquires lifetime runtime ownership for one exact session.
pub fn claim_session(
    project_root: &Path,
    session_id: &tau_proto::SessionId,
) -> io::Result<SessionClaim> {
    prepare_harnesses_dir()?;
    validate_socket_path(&socket_path(&harness_path_for_session(session_id)))?;
    verify_runtime_lock_support()?;
    let claim_path = claim_path(session_id);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = options
        .open(&claim_path)
        .map_err(|source| runtime_path_io_error("open session claim", &claim_path, source))?;
    lock_session(file, claim_path, project_root, session_id)
}

fn lock_session(
    file: File,
    claim_path: PathBuf,
    project_root: &Path,
    session_id: &tau_proto::SessionId,
) -> io::Result<SessionClaim> {
    validate_claim_file(&file, &claim_path)?;
    fs2::FileExt::try_lock_exclusive(&file)
        .map_err(|source| runtime_path_io_error("lock session claim", &claim_path, source))?;
    let metadata = file
        .metadata()
        .map_err(|source| runtime_path_io_error("inspect session claim", &claim_path, source))?;
    let identity = FileIdentity::from_metadata(&metadata);
    validate_path_identity(&claim_path, identity)?;
    let mut claim = SessionClaim {
        file,
        identity,
        claim_path,
        socket_path: PathBuf::new(),
        inherited: false,
        record: ClaimRecord {
            version: CLAIM_VERSION,
            socket_prefix_len: MIN_PREFIX,
            session_id: session_id.clone(),
            project_root: project_root.to_path_buf(),
            peer_entrypoint: false,
        },
    };
    claim.file.set_len(0)?;
    // Even the creator of this inode may have lost the first flock to
    // another starter that crashed before we acquired it.
    claim.reserve_socket()?;
    Ok(claim)
}

/// Acquires a session claim under an explicit runtime parent.
///
/// This is intended for embedded hosts and hermetic integration tests that do
/// not use the ambient `XDG_RUNTIME_DIR`.
pub fn claim_session_in(
    runtime_parent: &Path,
    project_root: &Path,
    session_id: &tau_proto::SessionId,
) -> io::Result<SessionClaim> {
    with_runtime_dir(Some(runtime_parent), || {
        claim_session(project_root, session_id)
    })
}

/// Checks that a session socket pathname fits the platform's Unix socket
/// address.
pub fn validate_socket_path(path: &Path) -> io::Result<()> {
    SocketAddr::from_pathname(path)
        .map(|_| ())
        .map_err(|source| {
            io::Error::new(
                source.kind(),
                format!("invalid runtime socket path `{}`: {source}; choose a shorter TAU_HARNESS_RUNTIME_DIR", path.display()),
            )
        })
}

fn verify_runtime_lock_support() -> io::Result<()> {
    let claims_dir = claims_dir();
    reject_known_network_filesystem(&claims_dir)?;
    let path = claims_dir.join(format!(".flock-test-{:016x}", rand::random::<u64>()));
    let first = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|source| runtime_path_io_error("create runtime lock probe", &path, source))?;
    let second = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|source| runtime_path_io_error("open runtime lock probe", &path, source))?;
    fs2::FileExt::try_lock_exclusive(&first)
        .map_err(|source| runtime_path_io_error("lock runtime lock probe", &path, source))?;
    let result = fs2::FileExt::try_lock_exclusive(&second);
    let _ = std::fs::remove_file(&path);
    match result {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Ok(()) => Err(io::Error::other(
            "runtime filesystem does not enforce independent-open flock exclusion",
        )),
        Err(source) => Err(runtime_path_io_error(
            "verify runtime lock exclusion",
            &path,
            source,
        )),
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn reject_known_network_filesystem(path: &Path) -> io::Result<()> {
    use std::ffi::CString;

    let encoded = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "runtime path contains NUL"))?;
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `encoded` is NUL terminated and `stats` points to writable
    // storage.
    if unsafe { libc::statfs(encoded.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(runtime_path_io_error(
            "inspect runtime filesystem",
            path,
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: successful `statfs` initialized the output structure.
    let kind = unsafe { stats.assume_init() }.f_type as u64;
    const NFS_SUPER_MAGIC: u64 = 0x6969;
    const SMB_SUPER_MAGIC: u64 = 0x517B;
    const CIFS_MAGIC_NUMBER: u64 = 0xFF53_4D42;
    const CODA_SUPER_MAGIC: u64 = 0x7375_7245;
    const AFS_SUPER_MAGIC: u64 = 0x5346_414F;
    if matches!(
        kind,
        NFS_SUPER_MAGIC | SMB_SUPER_MAGIC | CIFS_MAGIC_NUMBER | CODA_SUPER_MAGIC | AFS_SUPER_MAGIC
    ) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "runtime claims require a local filesystem with coherent flock semantics",
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn reject_known_network_filesystem(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub(crate) fn validate_claim_file(file: &File, path: &Path) -> io::Result<()> {
    let metadata = file
        .metadata()
        .map_err(|source| runtime_path_io_error("inspect session claim", path, source))?;
    if !metadata.file_type().is_file()
        || metadata.uid() != current_euid()
        || metadata.nlink() != 1
        || metadata.permissions().mode() & 0o777 != 0o600
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("invalid runtime claim `{}`", path.display()),
        ));
    }
    Ok(())
}

fn validate_path_identity(path: &Path, expected: FileIdentity) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|source| runtime_path_io_error("inspect session claim path", path, source))?;
    if metadata.file_type().is_symlink() || FileIdentity::from_metadata(&metadata) != expected {
        return Err(io::Error::other("runtime claim pathname changed"));
    }
    Ok(())
}

/// Content-free causes retain only code-owned labels and standard I/O kinds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClaimReadFailure {
    /// Inspecting the open file failed.
    Metadata(io::ErrorKind),
    /// Rewinding the open file failed.
    Seek(io::ErrorKind),
    /// Reading the bounded record failed.
    Read(io::ErrorKind),
    /// The record exceeded the fixed byte budget.
    TooLarge,
    /// The decoded schema version is not supported.
    UnsupportedVersion,
    /// CBOR grammar was invalid.
    CborSyntax,
    /// CBOR input ended before a complete value was decoded.
    CborIncomplete,
    /// Typed deserialization rejected the record.
    ///
    /// Missing fields, wrong types, duplicate fields, and invalid identities
    /// stay grouped: distinguishing them would require parsing serde prose or
    /// changing the parser, neither of which is necessary for safe diagnostics.
    TypedData,
}

impl ClaimReadFailure {
    fn is_decode(self) -> bool {
        matches!(
            self,
            Self::CborSyntax | Self::CborIncomplete | Self::TypedData
        )
    }
}

impl std::fmt::Display for ClaimReadFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Metadata(kind) => write!(formatter, "metadata I/O: {kind}"),
            Self::Seek(kind) => write!(formatter, "seek I/O: {kind}"),
            Self::Read(kind) => write!(formatter, "read I/O: {kind}"),
            Self::TooLarge => formatter.write_str("record too large"),
            Self::UnsupportedVersion => formatter.write_str("unsupported schema version"),
            Self::CborSyntax => formatter.write_str("CBOR syntax"),
            Self::CborIncomplete => formatter.write_str("incomplete CBOR input"),
            Self::TypedData => formatter.write_str("typed schema/data rejection"),
        }
    }
}

fn read_claim(file: &mut File) -> Result<ClaimRecord, ClaimReadFailure> {
    use ciborium::de::Error;

    if file
        .metadata()
        .map_err(|error| ClaimReadFailure::Metadata(error.kind()))?
        .len()
        > MAX_CLAIM_BYTES
    {
        return Err(ClaimReadFailure::TooLarge);
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| ClaimReadFailure::Seek(error.kind()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CLAIM_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ClaimReadFailure::Read(error.kind()))?;
    if bytes.len() as u64 > MAX_CLAIM_BYTES {
        return Err(ClaimReadFailure::TooLarge);
    }
    let record: ClaimRecord =
        tau_proto::decode_message_from_slice(&bytes).map_err(|error| match error {
            Error::Io(error) => match error.kind() {
                io::ErrorKind::UnexpectedEof => ClaimReadFailure::CborIncomplete,
                io::ErrorKind::InvalidData => ClaimReadFailure::CborSyntax,
                kind => ClaimReadFailure::Read(kind),
            },
            Error::Syntax(_) | Error::RecursionLimitExceeded => ClaimReadFailure::CborSyntax,
            Error::Semantic(..) => ClaimReadFailure::TypedData,
        })?;
    if record.version != CLAIM_VERSION {
        return Err(ClaimReadFailure::UnsupportedVersion);
    }
    if !(MIN_PREFIX..=MAX_PREFIX).contains(&record.socket_prefix_len) {
        return Err(ClaimReadFailure::TypedData);
    }
    Ok(record)
}

fn read_contended_claim_until(
    file: &mut File,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<ClaimRecord, ClaimScanFailure> {
    let retry_deadline = deadline.min(Instant::now() + CLAIM_PUBLICATION_GRACE);
    loop {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(ClaimScanFailure::DeadlineExpired);
        }
        match read_claim(file) {
            Ok(record) => return Ok(record),
            Err(error) if error.is_decode() && Instant::now() < retry_deadline => {
                #[cfg(test)]
                if let Some(barriers) = TEST_CLAIM_READ_RETRY_BARRIERS
                    .lock()
                    .expect("claim retry barriers lock poisoned")
                    .clone()
                {
                    barriers.0.wait();
                    barriers.1.wait();
                }
                std::thread::sleep(
                    CLAIM_READ_RETRY_DELAY
                        .min(retry_deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(error) if error.is_decode() => {
                return Err(ClaimScanFailure::DecodeAfterPublicationGrace(error));
            }
            Err(error) => return Err(ClaimScanFailure::ReadClaim(error)),
        }
    }
}

/// Resolves one exact running session to its reserved socket stem.
pub fn find_harness_for_session(
    session_id: &str,
) -> Result<Option<PathBuf>, FindHarnessForSessionError> {
    find_running_harness_for_session(session_id).map(|found| found.map(|(stem, _)| stem))
}

/// Resolves one exact running session to its socket stem and daemon-reported
/// metadata.
pub fn find_running_harness_for_session(
    session_id: &str,
) -> Result<Option<(PathBuf, RunningSession)>, FindHarnessForSessionError> {
    find_harness_for_session_until(
        session_id,
        Instant::now() + DISCOVERY_TIMEOUT,
        &AtomicBool::new(false),
    )
}

/// Resolves one exact running session within an absolute deadline.
pub(crate) fn find_harness_for_session_until(
    session_id: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Option<(PathBuf, RunningSession)>, FindHarnessForSessionError> {
    find_harness_for_session_with_timing(
        session_id,
        deadline,
        cancelled,
        ExactProbeTiming::FastStages,
        None,
    )
}

/// Resolves one targeted message recipient with a bounded post-connect
/// handshake.
#[cfg(test)]
pub(crate) fn find_harness_for_message_delivery_until(
    session_id: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Option<PathBuf>, FindHarnessForSessionError> {
    find_harness_for_session_with_timing(
        session_id,
        deadline,
        cancelled,
        ExactProbeTiming::MessageDelivery,
        None,
    )
    .map(|found| found.map(|(stem, _)| stem))
}

/// Resolves one targeted outbound message only when its canonical project root
/// is admitted by the caller's session-wide policy.
pub(crate) fn find_permitted_message_target_until(
    session_id: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
    policy: &Access,
) -> Result<MessageTargetLookup, FindHarnessForSessionError> {
    #[cfg(test)]
    if let Some(target) = test_permitted_message_target(session_id, policy) {
        return Ok(MessageTargetLookup::Found(target));
    }
    let Some((harness_path, _)) = find_harness_for_session_with_timing(
        session_id,
        deadline,
        cancelled,
        ExactProbeTiming::MessageDelivery,
        Some(policy),
    )?
    else {
        return Ok(MessageTargetLookup::Unavailable);
    };
    let claim_path =
        claim_path(&tau_proto::SessionId::parse(session_id).map_err(|_| incomplete(session_id))?);
    // A live probe already succeeded. Losing its claim before capture must
    // not be reported as an ordinary missing session.
    Ok(permitted_message_target(
        session_id,
        harness_path,
        claim_path,
        policy,
        deadline,
        cancelled,
    )?
    .map_or(MessageTargetLookup::Unavailable, MessageTargetLookup::Found))
}

/// Revalidates the exact claim/root and socket pathname identity after target
/// admission and before message bytes are submitted.
pub(crate) fn message_target_still_permitted(
    target: &PermittedMessageTarget,
    policy: &Access,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> bool {
    #[cfg(test)]
    if let Some(current) = test_permitted_message_target(target.session_id.as_str(), policy) {
        return current == *target;
    }
    permitted_message_target(
        target.session_id.as_str(),
        target.harness_path.clone(),
        target.claim_path.clone(),
        policy,
        deadline,
        cancelled,
    )
    .is_ok_and(|current| current.as_ref() == Some(target))
}

fn permitted_message_target(
    session_id: &str,
    harness_path: PathBuf,
    claim_path: PathBuf,
    policy: &Access,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Option<PermittedMessageTarget>, FindHarnessForSessionError> {
    let session_id = tau_proto::SessionId::parse(session_id).map_err(|_| incomplete(session_id))?;
    let Some((record, socket_identity)) =
        stable_claim_and_socket(&claim_path, &session_id, &harness_path, deadline, cancelled)?
    else {
        return Ok(None);
    };
    if !policy.allows(&record.project_root) {
        return Ok(None);
    }
    Ok(Some(PermittedMessageTarget {
        project_root: record.project_root,
        session_id,
        harness_path,
        claim_path,
        socket_identity,
    }))
}

fn stable_claim_and_socket(
    claim_path: &Path,
    session_id: &tau_proto::SessionId,
    harness_path: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Option<(ClaimRecord, FileIdentity)>, FindHarnessForSessionError> {
    let permit = wait_for_lookup_capacity(deadline, cancelled, TargetCapturePermit::try_acquire)
        .ok_or_else(|| incomplete(session_id.as_str()))?;
    let claim_path = claim_path.to_path_buf();
    let session_id = session_id.clone();
    let worker_session_id = session_id.clone();
    let harness_path = harness_path.to_path_buf();
    let (tx, rx) = mpsc::sync_channel(1);
    ensure_lookup_active(&session_id, deadline, cancelled)?;
    std::thread::spawn(move || {
        let _permit = permit;
        #[cfg(test)]
        {
            let delay = TEST_TARGET_CAPTURE_DELAY_MS.load(Ordering::Acquire);
            if delay != 0 {
                TEST_TARGET_CAPTURE_DELAY_STARTED.fetch_add(1, Ordering::AcqRel);
                std::thread::sleep(Duration::from_millis(delay as u64));
            }
        }
        let result = stable_claim_and_socket_raw(&claim_path, &worker_session_id, &harness_path);
        let _ = tx.send(result);
    });
    loop {
        ensure_lookup_active(&session_id, deadline, cancelled)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(25))) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(incomplete(session_id.as_str()));
            }
        }
    }
}

fn stable_claim_and_socket_raw(
    claim_path: &Path,
    session_id: &tau_proto::SessionId,
    harness_path: &Path,
) -> Result<Option<(ClaimRecord, FileIdentity)>, FindHarnessForSessionError> {
    let Some(before) = read_exact_claim(claim_path, session_id)? else {
        return Ok(None);
    };
    if before.stem(
        harness_path
            .parent()
            .ok_or_else(|| incomplete(session_id.as_str()))?,
    ) != harness_path
    {
        return Err(incomplete(session_id.as_str()));
    }
    let socket_path = socket_path(harness_path);
    let metadata =
        std::fs::symlink_metadata(&socket_path).map_err(|_| incomplete(session_id.as_str()))?;
    if !metadata.file_type().is_socket() || metadata.uid() != current_euid() {
        return Err(incomplete(session_id.as_str()));
    }
    let socket_identity = FileIdentity::from_metadata(&metadata);
    let Some(after) = read_exact_claim(claim_path, session_id)? else {
        return Ok(None);
    };
    if before != after {
        return Err(incomplete(session_id.as_str()));
    }
    Ok(Some((after, socket_identity)))
}

fn read_exact_claim(
    path: &Path,
    session_id: &tau_proto::SessionId,
) -> Result<Option<ClaimRecord>, FindHarnessForSessionError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(incomplete(session_id.as_str())),
    };
    validate_claim_file(&file, path).map_err(|_| incomplete(session_id.as_str()))?;
    let identity = FileIdentity::from_metadata(
        &file
            .metadata()
            .map_err(|_| incomplete(session_id.as_str()))?,
    );
    validate_path_identity(path, identity).map_err(|_| incomplete(session_id.as_str()))?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(_) => return Err(incomplete(session_id.as_str())),
    }
    let record = read_claim(&mut file).map_err(|_| incomplete(session_id.as_str()))?;
    if record.session_id != *session_id {
        return Err(incomplete(session_id.as_str()));
    }
    Ok(Some(record))
}

fn ensure_lookup_active(
    session_id: &tau_proto::SessionId,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), FindHarnessForSessionError> {
    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Err(incomplete(session_id.as_str()));
    }
    Ok(())
}

fn find_harness_for_session_with_timing(
    session_id: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
    probe_timing: ExactProbeTiming,
    policy: Option<&Access>,
) -> Result<Option<(PathBuf, RunningSession)>, FindHarnessForSessionError> {
    let parsed = tau_proto::SessionId::parse(session_id).map_err(|_| incomplete(session_id))?;
    let path = claim_path(&parsed);
    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Err(incomplete(session_id));
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(incomplete(session_id)),
    };
    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Err(incomplete(session_id));
    }
    if validate_claim_file(&file, &path).is_err() {
        return Err(incomplete(session_id));
    }
    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Err(incomplete(session_id));
    }
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => {
            let identity =
                FileIdentity::from_metadata(&file.metadata().map_err(|_| incomplete(session_id))?);
            validate_path_identity(&path, identity).map_err(|_| incomplete(session_id))?;
            if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err(incomplete(session_id));
            }
            Ok(None)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            let identity =
                FileIdentity::from_metadata(&file.metadata().map_err(|_| incomplete(session_id))?);
            validate_path_identity(&path, identity).map_err(|_| incomplete(session_id))?;
            if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err(incomplete(session_id));
            }
            let record = read_claim(&mut file).map_err(|_| incomplete(session_id))?;
            #[cfg(test)]
            if TEST_CANCEL_AFTER_CLAIM_READ.swap(false, Ordering::AcqRel) {
                cancelled.store(true, Ordering::Release);
            }
            if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err(incomplete(session_id));
            }
            if record.session_id != parsed
                || session_key(&record.session_id) != session_key(&parsed)
            {
                return Err(incomplete(session_id));
            }
            if policy.is_some_and(|policy| !policy.allows(&record.project_root)) {
                return Ok(None);
            }
            let stem = record.stem(&sockets_dir());
            let session = probe_exact_session(&stem, &parsed, deadline, cancelled, probe_timing)
                .ok_or_else(|| incomplete(session_id))?;
            Ok(Some((stem, session)))
        }
        Err(_) => Err(incomplete(session_id)),
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ExactProbeTiming {
    FastStages,
    MessageDelivery,
}

impl ExactProbeTiming {
    fn post_connect_deadline(self, overall_deadline: Instant, now: Instant) -> Instant {
        match self {
            Self::FastStages => overall_deadline,
            Self::MessageDelivery => overall_deadline.min(now + MESSAGE_DELIVERY_HANDSHAKE_TIMEOUT),
        }
    }

    fn initial_io_timeout(
        self,
        overall_deadline: Instant,
        cancelled: &AtomicBool,
        now: Instant,
    ) -> Option<Duration> {
        match self {
            Self::FastStages => probe_remaining_at(overall_deadline, cancelled, now),
            Self::MessageDelivery => deadline_remaining_at(overall_deadline, cancelled, now)
                .map(|remaining| remaining.min(MESSAGE_DELIVERY_HANDSHAKE_TIMEOUT)),
        }
    }

    fn remaining(
        self,
        deadline: Instant,
        cancelled: &AtomicBool,
        now: Instant,
    ) -> Option<Duration> {
        match self {
            Self::FastStages => probe_remaining_at(deadline, cancelled, now),
            Self::MessageDelivery => deadline_remaining_at(deadline, cancelled, now),
        }
    }

    fn receive_timeout(self, remaining: Duration) -> Duration {
        match self {
            Self::FastStages => remaining,
            Self::MessageDelivery => remaining.min(MESSAGE_DELIVERY_CANCELLATION_POLL_TIMEOUT),
        }
    }
}

fn incomplete(session_id: &str) -> FindHarnessForSessionError {
    FindHarnessForSessionError::Incomplete {
        session_id: session_id.to_owned(),
    }
}

fn probe_exact_session(
    stem: &Path,
    session_id: &tau_proto::SessionId,
    deadline: Instant,
    cancelled: &AtomicBool,
    timing: ExactProbeTiming,
) -> Option<RunningSession> {
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let connect_timeout = probe_remaining(deadline, cancelled)?;
    let io_timeout = timing.initial_io_timeout(deadline, cancelled, Instant::now())?;
    let mut peer = tau_socket::SocketPeer::connect_with_timeouts(
        socket_path(stem),
        connect_timeout,
        io_timeout,
    )
    .ok()?;
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let handshake_deadline = timing.post_connect_deadline(deadline, Instant::now());
    peer.set_write_timeout(timing.remaining(handshake_deadline, cancelled, Instant::now())?)
        .ok()?;
    peer.send(&tau_proto::HarnessInputMessage::Hello(tau_proto::Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: tau_proto::ExtensionName::parse("tau-runtime-probe").ok()?,
        client_kind: tau_proto::ClientKind::Ui,
        expected_session_id: Some(session_id.clone()),
        capabilities: Vec::new(),
    }))
    .ok()?;
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    match receive_exact_probe_message(&mut peer, timing, handshake_deadline, cancelled)? {
        tau_socket::SocketReceive::Message {
            message: tau_proto::HarnessOutputMessage::SessionAccepted(accepted),
        } if accepted.session_id == *session_id => {}
        _ => return None,
    }
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let request_id = "runtime-probe".to_owned();
    peer.set_write_timeout(timing.remaining(handshake_deadline, cancelled, Instant::now())?)
        .ok()?;
    peer.send(&tau_proto::HarnessInputMessage::GetCurrentSession(
        tau_proto::GetCurrentSession {
            request_id: request_id.clone(),
        },
    ))
    .ok()?;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        match receive_exact_probe_message(&mut peer, timing, handshake_deadline, cancelled)? {
            tau_socket::SocketReceive::Message {
                message: tau_proto::HarnessOutputMessage::CurrentSessionResult(result),
            } if result.request_id == request_id && result.session_id == *session_id => {
                return Some(RunningSession {
                    session_id: result.session_id,
                    project_root: result.project_root,
                });
            }
            tau_socket::SocketReceive::Message { .. } => {}
            _ => return None,
        }
    }
}

fn receive_exact_probe_message(
    peer: &mut tau_socket::SocketPeer,
    timing: ExactProbeTiming,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Option<tau_socket::SocketReceive> {
    loop {
        let remaining = timing.remaining(deadline, cancelled, Instant::now())?;
        let received = peer.recv_timeout(timing.receive_timeout(remaining)).ok()?;
        if timing == ExactProbeTiming::MessageDelivery
            && matches!(received, tau_socket::SocketReceive::Timeout)
        {
            continue;
        }
        return Some(received);
    }
}

/// Lists every contended exact session claim and verifies its responder.
pub fn list_running_sessions() -> io::Result<Vec<RunningSession>> {
    let deadline = Instant::now() + DISCOVERY_TIMEOUT;
    let permit = DiscoveryCallPermit::try_acquire()
        .ok_or_else(|| io::Error::other("running-session discovery is busy"))?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let scan_cancelled = Arc::clone(&cancelled);
    let scan_permit = permit.clone();
    let scan_dir = claims_dir();
    let (scan_tx, scan_rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _permit = scan_permit;
        #[cfg(test)]
        let _worker = DiscoveryWorkerGuard::new();
        let result = list_running_claim_records_until(&scan_dir, deadline, &scan_cancelled);
        let _ = scan_tx.send(result);
    });
    let records = receive_claim_scan(scan_rx, deadline, &cancelled)?;
    let mut sessions = Vec::with_capacity(records.len());
    for record in records {
        let stem = record.stem(&sockets_dir());
        let running = probe_exact_session(
            &stem,
            &record.session_id,
            deadline,
            &cancelled,
            ExactProbeTiming::FastStages,
        )
        .ok_or_else(|| io::Error::other("contended runtime claim is not responding"))?;
        sessions.push(running);
    }
    drop(permit);
    sessions.sort_by(|left, right| {
        left.session_id
            .cmp(&right.session_id)
            .then(left.project_root.cmp(&right.project_root))
    });
    Ok(sessions)
}

/// Lists every exact-admitted responder while counting individually incomplete
/// contended claims.
///
/// Claim-directory traversal remains strict. This tolerant responder policy is
/// intended for explicit diagnostic listing and advisory user-selected
/// completion, not implicit target selection.
pub fn list_running_sessions_tolerant() -> io::Result<RunningSessionSnapshot> {
    let deadline = Instant::now() + DISCOVERY_TIMEOUT;
    let permit = DiscoveryCallPermit::try_acquire()
        .ok_or_else(|| io::Error::other("running-session discovery is busy"))?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let scan_cancelled = Arc::clone(&cancelled);
    let scan_permit = permit.clone();
    let scan_dir = claims_dir();
    let (scan_tx, scan_rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _permit = scan_permit;
        #[cfg(test)]
        let _worker = DiscoveryWorkerGuard::new();
        let result = list_running_claim_records_until(&scan_dir, deadline, &scan_cancelled);
        let _ = scan_tx.send(result);
    });
    let mut records = receive_claim_scan(scan_rx, deadline, &cancelled)?;
    records.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    let candidate_count = records.len();
    let socket_dir = sockets_dir();
    let queue = Arc::new(Mutex::new(
        records
            .into_iter()
            .map(|record| {
                let stem = record.stem(&socket_dir);
                (record, stem)
            })
            .collect::<std::collections::VecDeque<_>>(),
    ));
    let workers = MAX_DISCOVERY_PROBES.min(candidate_count);
    let (tx, rx) = mpsc::channel();
    let mut sessions = Vec::with_capacity(candidate_count);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let tx = tx.clone();
            let cancelled = Arc::clone(&cancelled);
            scope.spawn(move || {
                #[cfg(test)]
                let _worker = DiscoveryWorkerGuard::new();
                loop {
                    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                        break;
                    }
                    let Some(slot) = DiscoveryProbeSlot::acquire(deadline, &cancelled) else {
                        break;
                    };
                    let candidate = queue.lock().expect("queue poisoned").pop_front();
                    let Some((record, stem)) = candidate else {
                        break;
                    };
                    let probe_deadline = candidate_probe_deadline(deadline);
                    let running = probe_exact_session(
                        &stem,
                        &record.session_id,
                        probe_deadline,
                        &cancelled,
                        ExactProbeTiming::FastStages,
                    );
                    drop(slot);
                    if tx.send(running).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(remaining) {
                Ok(Some(running)) => sessions.push(running),
                Ok(None) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
        cancelled.store(true, Ordering::Release);
        discovery_probe_slots().1.notify_all();
    });
    sessions.extend(rx.try_iter().flatten());
    drop(permit);
    sessions.sort_by(|left, right| {
        left.session_id
            .cmp(&right.session_id)
            .then(left.project_root.cmp(&right.project_root))
    });
    Ok(RunningSessionSnapshot {
        incomplete_claims: candidate_count.saturating_sub(sessions.len()),
        sessions,
    })
}

/// Discovers exact live sessions that advertise an inter-harness entrypoint.
#[cfg(test)]
pub(crate) fn discover_peer_sessions(
    query: Option<&str>,
    limit: usize,
    current_session_id: &str,
    permit: DiscoveryCallPermit,
) -> PeerSessionSnapshot {
    discover_peer_sessions_with_policy(
        query,
        limit,
        if current_session_id.is_empty() {
            "fixture-caller"
        } else {
            current_session_id
        },
        permit,
        &test_access(),
    )
}

/// Discovers exact live sessions admitted by the caller's project-root policy.
pub(crate) fn discover_peer_sessions_with_policy(
    query: Option<&str>,
    limit: usize,
    current_session_id: &str,
    permit: DiscoveryCallPermit,
    policy: &Access,
) -> PeerSessionSnapshot {
    let deadline = Instant::now() + DISCOVERY_TIMEOUT;
    let cancelled = Arc::new(AtomicBool::new(false));
    let scan_dir = claims_dir();
    let claim_dir_for_capture = scan_dir.clone();
    let socket_dir = sockets_dir();
    let scan_cancelled = Arc::clone(&cancelled);
    let scan_permit = permit.clone();
    let (scan_tx, scan_rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _permit = scan_permit;
        #[cfg(test)]
        let _worker = DiscoveryWorkerGuard::new();
        let result = list_running_claim_records_until(&scan_dir, deadline, &scan_cancelled);
        let _ = scan_tx.send(result);
    });
    let scan_result = deadline
        .checked_duration_since(Instant::now())
        .and_then(|remaining| scan_rx.recv_timeout(remaining).ok());
    let Some(Ok(mut records)) = scan_result else {
        cancelled.store(true, Ordering::Release);
        discovery_probe_slots().1.notify_all();
        return incomplete_peer_snapshot();
    };
    prioritize_peer_claims(&mut records, current_session_id);

    let queue = Arc::new(Mutex::new(
        records
            .into_iter()
            .filter(|record| {
                record.peer_entrypoint
                    && (record.session_id.as_str() == current_session_id
                        || policy.allows(&record.project_root))
            })
            .map(|record| {
                let harness_path = record.stem(&socket_dir);
                let claim_path = claim_dir_for_capture
                    .join(session_key(&record.session_id))
                    .with_extension(CLAIM_EXTENSION);
                (record, harness_path, claim_path)
            })
            .collect::<std::collections::VecDeque<_>>(),
    ));
    let workers = MAX_DISCOVERY_PROBES.min(queue.lock().expect("queue poisoned").len());
    let (tx, rx) = mpsc::channel();
    let mut available = Vec::new();
    let mut incomplete = false;
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let tx = tx.clone();
            let cancelled = Arc::clone(&cancelled);
            scope.spawn(move || {
                #[cfg(test)]
                let _worker = DiscoveryWorkerGuard::new();
                loop {
                    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                        break;
                    }
                    let Some(slot) = DiscoveryProbeSlot::acquire(deadline, &cancelled) else {
                        break;
                    };
                    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                        drop(slot);
                        break;
                    }
                    let candidate = queue.lock().expect("queue poisoned").pop_front();
                    let Some((scanned, harness_path, claim_path)) = candidate else {
                        break;
                    };
                    let probe_deadline = candidate_probe_deadline(deadline);
                    let current = scanned.session_id.as_str() == current_session_id;
                    let captured = stable_claim_and_socket(
                        &claim_path,
                        &scanned.session_id,
                        &harness_path,
                        probe_deadline,
                        &cancelled,
                    );
                    let (record, outcome) = match captured {
                        Ok(Some((record, socket_identity)))
                            if record.peer_entrypoint
                                && (current || policy.allows(&record.project_root)) =>
                        {
                            let target = PeerDiscoveryTarget {
                                record,
                                harness_path,
                                claim_path,
                                socket_identity,
                            };
                            let outcome = probe_peer_entrypoint(
                                &target,
                                current_session_id,
                                policy,
                                probe_deadline,
                                &cancelled,
                            );
                            (target.record, outcome)
                        }
                        Ok(Some((record, _))) => (record, PeerProbeOutcome::Unavailable),
                        Ok(None) => (scanned, PeerProbeOutcome::Unavailable),
                        Err(_) => (scanned, PeerProbeOutcome::Incomplete),
                    };
                    if tx.send((record, outcome)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                incomplete = true;
                break;
            };
            match rx.recv_timeout(remaining) {
                Ok((record, PeerProbeOutcome::Available)) => available.push(record),
                Ok((_, PeerProbeOutcome::Unavailable)) => {}
                Ok((_, PeerProbeOutcome::Incomplete)) => incomplete = true,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    incomplete = true;
                    break;
                }
            }
        }
        if !queue.lock().expect("queue poisoned").is_empty() {
            incomplete = true;
        }
        cancelled.store(true, Ordering::Release);
        discovery_probe_slots().1.notify_all();
    });
    for (record, outcome) in rx.try_iter() {
        match outcome {
            PeerProbeOutcome::Available => available.push(record),
            PeerProbeOutcome::Unavailable => {}
            PeerProbeOutcome::Incomplete => incomplete = true,
        }
    }
    drop(permit);

    let needle = query.map(str::to_lowercase);
    let mut projected = available
        .into_iter()
        .filter_map(|record| {
            let project_label = record
                .project_root
                .file_name()
                .and_then(|value| value.to_str())
                .map(str::to_owned);
            let matches = needle.as_ref().is_none_or(|needle| {
                record.session_id.as_str().to_lowercase().contains(needle)
                    || project_label
                        .as_ref()
                        .is_some_and(|label| label.to_lowercase().contains(needle))
            });
            matches.then(|| PeerSession {
                current: record.session_id.as_str() == current_session_id,
                session_id: record.session_id.to_string(),
                project_label,
            })
        })
        .collect::<Vec<_>>();
    projected.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    let limit = limit.min(SESSION_DISCOVERY_MAX_RESULTS);
    let truncated = projected.len() > limit;
    projected.truncate(limit);
    PeerSessionSnapshot {
        sessions: projected,
        truncated,
        scan_truncated: incomplete,
    }
}

fn incomplete_peer_snapshot() -> PeerSessionSnapshot {
    PeerSessionSnapshot {
        sessions: Vec::new(),
        truncated: false,
        scan_truncated: true,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PeerProbeOutcome {
    Available,
    Unavailable,
    Incomplete,
}

fn probe_peer_entrypoint(
    target: &PeerDiscoveryTarget,
    caller: &str,
    policy: &Access,
    deadline: Instant,
    cancelled: &Arc<AtomicBool>,
) -> PeerProbeOutcome {
    if cancelled.load(Ordering::Acquire) {
        return PeerProbeOutcome::Incomplete;
    }
    let Some(timeout) = probe_remaining(deadline, cancelled) else {
        return PeerProbeOutcome::Incomplete;
    };
    let Ok(mut peer) = tau_socket::SocketPeer::connect_with_io_timeout(
        socket_path(&target.harness_path),
        timeout.min(PROBE_TIMEOUT),
    ) else {
        return PeerProbeOutcome::Incomplete;
    };
    if cancelled.load(Ordering::Acquire) {
        return PeerProbeOutcome::Incomplete;
    }
    let Ok(client_name) =
        tau_proto::ExtensionName::parse(crate::harness::EXTERNAL_AGENT_MESSAGE_CLIENT_NAME)
    else {
        return PeerProbeOutcome::Incomplete;
    };
    let Some(write_timeout) = probe_remaining(deadline, cancelled) else {
        return PeerProbeOutcome::Incomplete;
    };
    if peer.set_write_timeout(write_timeout).is_err() {
        return PeerProbeOutcome::Incomplete;
    }
    if peer
        .send(&tau_proto::HarnessInputMessage::Hello(tau_proto::Hello {
            declaration_inspection: false,
            build_identity: None,
            protocol_version: tau_proto::PROTOCOL_VERSION,
            client_name,
            client_kind: tau_proto::ClientKind::External,
            expected_session_id: Some(target.record.session_id.clone()),
            capabilities: Vec::new(),
        }))
        .is_err()
        || cancelled.load(Ordering::Acquire)
    {
        return PeerProbeOutcome::Incomplete;
    }
    let Some(receive_timeout) = probe_remaining(deadline, cancelled) else {
        return PeerProbeOutcome::Incomplete;
    };
    if !matches!(
        peer.recv_timeout(receive_timeout),
        Ok(tau_socket::SocketReceive::Message {
            message: tau_proto::HarnessOutputMessage::SessionAccepted(accepted),
        }) if accepted.session_id == target.record.session_id && accepted.harness_protocol_version.is_some_and(|v|v.supports_directional_peers())
    ) || cancelled.load(Ordering::Acquire)
    {
        return PeerProbeOutcome::Incomplete;
    }
    match peer_discovery_target_still_current(target, deadline, cancelled) {
        Ok(true) => {}
        Ok(false) => return PeerProbeOutcome::Unavailable,
        Err(_) => return PeerProbeOutcome::Incomplete,
    }
    let Ok(caller) = tau_proto::SessionId::parse(caller) else {
        return PeerProbeOutcome::Incomplete;
    };
    let request_id = tau_proto::ObservationId::random().to_string();
    let _guard = policy.register(
        request_id.clone(),
        target.record.session_id.clone(),
        None,
        deadline,
        cancelled,
    );
    let Some(write_timeout) = probe_remaining(deadline, cancelled) else {
        return PeerProbeOutcome::Incomplete;
    };
    if peer.set_write_timeout(write_timeout).is_err() {
        return PeerProbeOutcome::Incomplete;
    }
    if peer
        .send(&tau_proto::HarnessInputMessage::PeerSessionProbe(
            tau_proto::PeerSessionProbe {
                origin: Some(tau_proto::PeerProbeOrigin::Discover(caller)),
                request_id: request_id.clone(),
                session_id: target.record.session_id.clone(),
            },
        ))
        .is_err()
        || cancelled.load(Ordering::Acquire)
    {
        return PeerProbeOutcome::Incomplete;
    }
    let Some(receive_timeout) = probe_remaining(deadline, cancelled) else {
        return PeerProbeOutcome::Incomplete;
    };
    match peer.recv_timeout(receive_timeout) {
        Ok(tau_socket::SocketReceive::Message {
            message: tau_proto::HarnessOutputMessage::PeerSessionProbeResult(result),
        }) if !result.incomplete && result.request_id == request_id && result.available => {
            match peer_discovery_target_still_current(target, deadline, cancelled) {
                Ok(true) => PeerProbeOutcome::Available,
                Ok(false) => PeerProbeOutcome::Unavailable,
                Err(_) => PeerProbeOutcome::Incomplete,
            }
        }
        Ok(tau_socket::SocketReceive::Message {
            message: tau_proto::HarnessOutputMessage::PeerSessionProbeResult(result),
        }) if !result.incomplete && result.request_id == request_id => {
            PeerProbeOutcome::Unavailable
        }
        _ => PeerProbeOutcome::Incomplete,
    }
}

fn peer_discovery_target_still_current(
    target: &PeerDiscoveryTarget,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<bool, FindHarnessForSessionError> {
    stable_claim_and_socket(
        &target.claim_path,
        &target.record.session_id,
        &target.harness_path,
        deadline,
        cancelled,
    )
    .map(|current| {
        current.is_some_and(|(record, socket_identity)| {
            record == target.record && socket_identity == target.socket_identity
        })
    })
}

fn probe_remaining(deadline: Instant, cancelled: &AtomicBool) -> Option<Duration> {
    probe_remaining_at(deadline, cancelled, Instant::now())
}

fn candidate_probe_deadline(deadline: Instant) -> Instant {
    deadline.min(Instant::now() + PROBE_TIMEOUT)
}

fn prioritize_peer_claims(records: &mut [ClaimRecord], current_session_id: &str) {
    records.sort_by(|left, right| {
        let left_current = left.session_id.as_str() == current_session_id;
        let right_current = right.session_id.as_str() == current_session_id;
        right_current
            .cmp(&left_current)
            .then(left.session_id.cmp(&right.session_id))
    });
}

fn probe_remaining_at(deadline: Instant, cancelled: &AtomicBool, now: Instant) -> Option<Duration> {
    deadline_remaining_at(deadline, cancelled, now).map(|remaining| remaining.min(PROBE_TIMEOUT))
}

fn deadline_remaining_at(
    deadline: Instant,
    cancelled: &AtomicBool,
    now: Instant,
) -> Option<Duration> {
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    deadline.checked_duration_since(now)
}

fn list_running_claim_records_until(
    claims_directory: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Vec<ClaimRecord>, ClaimScanFailure> {
    #[cfg(test)]
    {
        let delay_ms = TEST_DISCOVERY_SCAN_DELAY
            .lock()
            .expect("scan delay lock poisoned")
            .as_ref()
            .filter(|(path, _)| path == claims_directory)
            .map(|(_, delay_ms)| *delay_ms);
        if let Some(delay_ms) = delay_ms {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
    }
    if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
        return Err(ClaimScanFailure::DeadlineExpired);
    }
    let entries = match std::fs::read_dir(claims_directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(ClaimScanFailure::ReadDirectory(error.kind())),
    };
    let mut records = Vec::new();
    let mut seen = HashSet::new();
    let mut visited = 0_usize;
    for entry in entries.take(MAX_DIRECTORY_ENTRIES + 1) {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(ClaimScanFailure::DeadlineExpired);
        }
        let path = entry
            .map_err(|error| ClaimScanFailure::ReadEntry(error.kind()))?
            .path();
        visited += 1;
        if MAX_DIRECTORY_ENTRIES < visited {
            return Err(ClaimScanFailure::EntryLimitExceeded);
        }
        if path.extension().and_then(|value| value.to_str()) != Some(CLAIM_EXTENSION) {
            continue;
        }
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let mut file = options
            .open(&path)
            .map_err(|error| ClaimScanFailure::OpenClaim(error.kind()))?;
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(ClaimScanFailure::DeadlineExpired);
        }
        validate_claim_file(&file, &path)
            .map_err(|error| ClaimScanFailure::ValidateClaim(error.kind()))?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(ClaimScanFailure::LockClaim(error.kind())),
        }
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(ClaimScanFailure::DeadlineExpired);
        }
        let record = read_contended_claim_until(&mut file, deadline, cancelled)?;
        let expected_name = format!("{}.{}", session_key(&record.session_id), CLAIM_EXTENSION);
        if path.file_name().and_then(|value| value.to_str()) != Some(expected_name.as_str()) {
            return Err(ClaimScanFailure::ClaimKeyMismatch);
        }
        if !seen.insert(record.session_id.clone()) {
            return Err(ClaimScanFailure::DuplicateSessionId);
        }
        records.push(record);
    }
    Ok(records)
}

#[cfg(test)]
fn list_running_claim_records() -> Result<Vec<ClaimRecord>, ClaimScanFailure> {
    list_running_claim_records_until(
        &claims_dir(),
        Instant::now() + DISCOVERY_TIMEOUT,
        &AtomicBool::new(false),
    )
}

fn receive_claim_scan(
    receiver: mpsc::Receiver<Result<Vec<ClaimRecord>, ClaimScanFailure>>,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> io::Result<Vec<ClaimRecord>> {
    let result = match deadline.checked_duration_since(Instant::now()) {
        Some(remaining) => match receiver.recv_timeout(remaining) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(ClaimScanFailure::DeadlineExpired),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ClaimScanFailure::WorkerStopped),
        },
        None => Err(ClaimScanFailure::DeadlineExpired),
    };
    result.map_err(|failure| {
        cancelled.store(true, Ordering::Release);
        let guidance = match failure {
            ClaimScanFailure::ReadClaim(_) | ClaimScanFailure::DecodeAfterPublicationGrace(_) => {
                "; the contended claim remains owned; discovery stopped conservatively; retain this category and investigate the owning Tau process/build through an authorized route"
            }
            _ => "",
        };
        io::Error::other(format!(
            "could not list every running session claim: {failure}{guidance}"
        ))
    })
}

fn discovery_probe_slots() -> &'static (Mutex<usize>, Condvar) {
    static SLOTS: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    SLOTS.get_or_init(|| (Mutex::new(MAX_DISCOVERY_PROBES), Condvar::new()))
}

struct DiscoveryProbeSlot;

impl DiscoveryProbeSlot {
    fn acquire(deadline: Instant, cancelled: &AtomicBool) -> Option<Self> {
        let (slots, changed) = discovery_probe_slots();
        let mut available = slots.lock().expect("probe slots poisoned");
        loop {
            if cancelled.load(Ordering::Acquire) {
                return None;
            }
            if let Some(next) = available.checked_sub(1) {
                *available = next;
                return Some(Self);
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let (next, timeout) = changed
                .wait_timeout(available, remaining)
                .expect("probe slot wait poisoned");
            available = next;
            if timeout.timed_out() {
                return None;
            }
        }
    }
}

impl Drop for DiscoveryProbeSlot {
    fn drop(&mut self) {
        let (slots, changed) = discovery_probe_slots();
        *slots.lock().expect("probe slots poisoned") += 1;
        changed.notify_one();
    }
}

#[cfg(test)]
struct DiscoveryWorkerGuard;

#[cfg(test)]
impl DiscoveryWorkerGuard {
    fn new() -> Self {
        ACTIVE_DISCOVERY_WORKERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

#[cfg(test)]
impl Drop for DiscoveryWorkerGuard {
    fn drop(&mut self) {
        ACTIVE_DISCOVERY_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
static TEST_PERMITTED_SESSION_HARNESSES: LazyLock<Mutex<HashMap<String, (PathBuf, PathBuf)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
fn test_permitted_message_target(
    session_id: &str,
    policy: &Access,
) -> Option<PermittedMessageTarget> {
    let (harness_path, project_root) = TEST_PERMITTED_SESSION_HARNESSES
        .lock()
        .expect("permitted test registry")
        .get(session_id)
        .cloned()?;
    if !policy.allows(&project_root) {
        return None;
    }
    let metadata = std::fs::symlink_metadata(socket_path(&harness_path)).ok()?;
    Some(PermittedMessageTarget {
        project_root,
        session_id: tau_proto::SessionId::parse(session_id).ok()?,
        claim_path: PathBuf::new(),
        harness_path,
        socket_identity: FileIdentity::from_metadata(&metadata),
    })
}

/// Registers one test-only permitted target with an authoritative project root.
#[cfg(test)]
pub(crate) fn register_test_permitted_session_harness(
    session_id: &str,
    path: PathBuf,
    project_root: PathBuf,
) -> impl Drop + use<> {
    TEST_PERMITTED_SESSION_HARNESSES
        .lock()
        .expect("permitted test registry")
        .insert(session_id.to_owned(), (path, project_root));
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_PERMITTED_SESSION_HARNESSES
                .lock()
                .expect("permitted test registry")
                .remove(&self.0);
        }
    }
    Guard(session_id.to_owned())
}

fn ensure_private_runtime_dir(path: &Path, preserve_existing_mode: bool) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|source| runtime_path_io_error("create runtime directory", path, source))?;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|source| runtime_path_io_error("inspect runtime directory", path, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() || metadata.uid() != current_euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("invalid runtime directory `{}`", path.display()),
        ));
    }
    if metadata.permissions().mode() & 0o777 != 0o700 {
        if preserve_existing_mode {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("runtime directory `{}` must have mode 0700", path.display()),
            ));
        }
        std::fs::set_permissions(path, Permissions::from_mode(0o700)).map_err(|source| {
            runtime_path_io_error("set runtime directory permissions", path, source)
        })?;
    }
    Ok(())
}

#[allow(unsafe_code)]
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and reads process credentials
    // only.
    unsafe { libc::geteuid() }
}

#[cfg(test)]
fn test_access() -> Access {
    Access::fixture(InterSessionPolicy {
        allow_project_roots: Some(vec![
            tau_config::inter_session_policy::ProjectRootGlob::new("/**".into())
                .expect("all fixture projects"),
        ]),
        ..Default::default()
    })
}
