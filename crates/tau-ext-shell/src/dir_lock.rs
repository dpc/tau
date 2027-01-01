//! Directory update lock manager for shell-owned mutating tools.
//!
//! The lock is advisory and owned by `tau-ext-shell`: reads never wait, while
//! shell/file update tools coordinate on canonical absolute directory paths.
//! Manual `dir_lock update` calls reserve a subtree for their owning agent, and
//! automatic writer locks serialize concrete mutating operations.
//!
//! Two storage backends are available. The default memory backend keeps the
//! historical process-local `LockState` protected by a mutex and condition
//! variable. The opt-in filesystem backend persists equivalent state in a
//! versioned JSON registry protected by `fs2` file locks, and each ext-shell
//! process holds a separate instance lease file so peers can reap records after
//! crashes. Filesystem owner identity is `{instance_id, agent_id}` internally
//! so equal visible agent ids from different ext-shell instances do not get
//! same-owner reentry, while user-facing diagnostics and `owner_agent_id`
//! recovery continue to use `AgentId`.

use std::io as path_std_io;

use crate::tools as path_crate_tools;

mod fs;
mod wait_blocker;
mod wait_output;
mod wake_generation;

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync as path_std_sync;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
#[cfg(test)]
use tau_proto::ToolUsePayload;
use tau_proto::{
    AgentId, CborValue, Event, ToolCallId, ToolCancelled, ToolError, ToolProgress, ToolResult,
    ToolResultKind, ToolStarted, ToolType, ToolUseState, ToolUseStatus,
};
use wait_blocker::{BlockerKind, WaitBlocker};

use self::fs::{
    FsAutoAcquireRequest, FsLockBackend, FsManualAcquireRequest, StateDirSource,
    default_fs_state_dir,
};
use self::wake_generation::DirLockWakeGeneration;
use crate::Output;
use crate::argument::{argument_text, optional_argument_text};
use crate::config::{DirLockBackendConfig, DirLockConfig};
use crate::display::{ToolFailure, ok_display};
use crate::response_order::{Change, Grants};
use crate::tool_lifecycle::ToolLifecycle;
#[cfg(test)]
use crate::tool_started_identity::ownership_probe;
use crate::tools::{
    APPLY_PATCH_TOOL_NAME, EDIT_TOOL_NAME, GPT_SHELL_TOOL_NAME, REPLACE_TOOL_NAME, SHELL_TOOL_NAME,
    WRITE_TOOL_NAME,
};

/// Agent-facing name of the directory locking tool.
pub(crate) const DIR_LOCK_TOOL_NAME: &str = "dir_lock";

const DEFAULT_LOCK_WAIT_LIVENESS_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_LOCK_ABANDONED_AFTER: Duration = Duration::from_secs(120);
const ABANDONED_LOCK_ERROR: &str = "dir_lock_abandoned";
const ABANDONED_LOCK_OUTPUT: &str = "Directory locked and inactive - possibly abandoned. Consider messaging the lock owner agent and/or force-unlocking with `dir_lock unlock` using `blocking_directory` as `directory` and `lock_owner_id` as `owner_agent_id`.";
const DUPLICATE_LOCK_ERROR: &str = "dir_lock_duplicate";
const DUPLICATE_LOCK_OUTPUT: &str = "Directory lock already held by this agent. Unlock the existing lock before locking another overlapping directory.";

/// FIFO identity for one queued directory-lock request.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct DirLockWaiterId(u64);

impl DirLockWaiterId {
    /// Construct an identity from its unchanged raw registry representation.
    const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// Advance the process-local counter with its existing arithmetic behavior.
    fn increment(&mut self) {
        self.0 += 1;
    }

    /// Advance the filesystem counter without excluding the maximum value.
    const fn saturating_next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Identity for one active automatic directory lock.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct DirLockAutoId(u64);

impl DirLockAutoId {
    /// Construct an identity from its unchanged raw registry representation.
    const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// Advance the process-local counter with its existing arithmetic behavior.
    fn increment(&mut self) {
        self.0 += 1;
    }

    /// Advance the filesystem counter without excluding the maximum value.
    const fn saturating_next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Monotonic generation persisted in the filesystem lock registry.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct FsRegistryGeneration(u64);

impl FsRegistryGeneration {
    /// Construct a generation from its unchanged raw registry representation.
    const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// Return the unchanged raw registry representation.
    const fn into_raw(self) -> u64 {
        self.0
    }

    /// Advance the generation without excluding the maximum value.
    const fn saturating_next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[cfg(test)]
#[derive(Debug)]
struct LockPauseForTest {
    reached: path_std_sync::mpsc::Sender<()>,
    resume: path_std_sync::mpsc::Receiver<()>,
}

#[derive(Clone, Copy, Debug)]
struct LockWaitPolicy {
    liveness_interval: Duration,
    abandoned_after: Duration,
}

impl Default for LockWaitPolicy {
    fn default() -> Self {
        Self {
            liveness_interval: DEFAULT_LOCK_WAIT_LIVENESS_INTERVAL,
            abandoned_after: DEFAULT_LOCK_ABANDONED_AFTER,
        }
    }
}

/// Manual lock state that appears stale to a waiting lock request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AbandonedLock {
    /// Agent that owns the blocking manual lock.
    pub(crate) owner: AgentId,
    /// Canonical manual lock directory blocking the request.
    pub(crate) dir: PathBuf,
    /// How long the lock has existed.
    pub(crate) held_for: Duration,
    /// How long it has been since the lock was acquired or used by an automatic
    /// tool.
    pub(crate) idle_for: Duration,
}

impl AbandonedLock {
    fn message(&self) -> String {
        ABANDONED_LOCK_ERROR.to_owned()
    }

    fn details(&self) -> CborValue {
        let directory = self.dir.display().to_string();
        let owner = self.owner.to_string();
        let idle = self.idle_for.as_secs();
        let held = self.held_for.as_secs();
        tau_proto::ToolOutput::new()
            .custom_header("blocking_directory", &directory)
            .custom_header("lock_owner_id", &owner)
            .custom_header("idle_seconds", idle.to_string())
            .custom_header("held_seconds", held.to_string())
            .body(ABANDONED_LOCK_OUTPUT)
            .data(CborValue::Map(vec![
                ("blocking_directory".into(), directory.into()),
                ("lock_owner_id".into(), owner.into()),
                ("idle_seconds".into(), idle.into()),
                ("held_seconds".into(), held.into()),
                ("body".into(), ABANDONED_LOCK_OUTPUT.into()),
            ]))
            .into_cbor()
            .expect("valid abandoned lock diagnostic")
    }

    pub(crate) fn tool_failure(&self) -> ToolFailure {
        ToolFailure::identifier(self.message())
            .with_args(self.dir.display().to_string())
            .with_details(self.details())
    }
}

/// Keep recovery arguments and guidance together in both diagnostic views.
pub(crate) fn lock_conflict_details(
    blocking_dir: &Path,
    uncovered_dir: Option<&Path>,
) -> CborValue {
    let mut output = tau_proto::ToolOutput::new();
    let mut data = Vec::new();
    let guidance = if let Some(uncovered_dir) = uncovered_dir {
        let requested = uncovered_dir.display().to_string();
        output = output.custom_header("requested_directory", &requested);
        data.push(("requested_directory".into(), requested.into()));
        "The automatic directory lock is outside your manual lock coverage. Release the existing lock or acquire a parent covering the requested directory."
    } else {
        DUPLICATE_LOCK_OUTPUT
    };
    let blocking = blocking_dir.display().to_string();
    output = output.custom_header("blocking_directory", &blocking);
    data.push(("blocking_directory".into(), blocking.into()));
    data.push(("body".into(), guidance.into()));
    output
        .body(guidance)
        .data(CborValue::Map(data))
        .into_cbor()
        .expect("valid lock diagnostic")
}

/// Shared state used by all ext-shell workers that participate in directory
/// update locking.
#[derive(Clone, Debug, Default)]
pub(crate) struct DirLockManager {
    inner: Arc<DirLockInner>,
}

#[derive(Debug, Default)]
struct DirLockInner {
    state: Mutex<LockState>,
    changed: Condvar,
    fs_backend: Mutex<Option<FsLockBackend>>,
    backend_gate: Mutex<()>,
    /// Serialize manual grant publication with ordinary unlock, independently
    /// of backend reconfiguration. Never held while queued.
    manual_publication: Mutex<()>,
    #[cfg(test)]
    observe_unlock: Mutex<Option<path_std_sync::mpsc::Sender<()>>>,
    #[cfg(test)]
    before_retirement: Mutex<Option<LockPauseForTest>>,
    #[cfg(test)]
    configure_pause: Mutex<Option<LockPauseForTest>>,
    #[cfg(test)]
    observe_admission: Mutex<Option<path_std_sync::mpsc::Sender<()>>>,
}

#[derive(Debug, Default)]
struct LockState {
    /// Process-local wake generation paired with `DirLockInner::changed`.
    ///
    /// Filesystem-backend waiters use this as the condvar predicate so
    /// same-process notifications cannot be lost between a registry check and a
    /// timed cross-process re-check sleep.
    wake_generation: DirLockWakeGeneration,
    /// Manual locks owned by agents in this process when using the memory
    /// backend.
    manual: Vec<ManualLock>,
    /// Automatic writer locks currently held by mutating tool calls.
    automatic: Vec<AutomaticLock>,
    /// Arrival-ordered memory-backend waiters.
    ///
    /// Granting is path-local FIFO: earlier waiters block only later requests
    /// whose directories overlap.
    waiters: VecDeque<Waiter>,
    /// Next FIFO waiter id, unique within this process-local state.
    next_waiter_id: DirLockWaiterId,
    /// Next automatic lock id, unique within this process-local state.
    next_auto_id: DirLockAutoId,
}

#[derive(Clone, Debug)]
struct ManualLock {
    /// Exact identity retained across a response's execution phases.
    grant: tau_proto::ObservationId,
    owner: AgentId,
    dir: PathBuf,
    acquired_at: Instant,
    last_used_at: Instant,
    active_auto_ids: Vec<DirLockAutoId>,
}

#[derive(Clone, Debug)]
struct AutomaticLock {
    id: DirLockAutoId,
    owner: AgentId,
    dirs: Vec<PathBuf>,
}

/// Manual directory lock removed by a user force-unlock action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ForceUnlockedLock {
    /// Agent that owned the manual lock.
    pub(crate) owner: AgentId,
    /// Canonical directory that was locked.
    pub(crate) dir: PathBuf,
}

#[derive(Clone, Debug)]
struct Waiter {
    id: DirLockWaiterId,
    call_id: ToolCallId,
    owner: AgentId,
    dirs: Vec<PathBuf>,
    kind: WaitKind,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum WaitKind {
    Manual,
    Automatic,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LockAcquireError {
    Cancelled,
    Abandoned(AbandonedLock),
    SelfConflict {
        uncovered_dir: PathBuf,
        held_dir: PathBuf,
    },
    NotCovered,
    Backend(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ManualLockAcquireError {
    Cancelled,
    AlreadyHeld { dir: PathBuf },
    Abandoned(AbandonedLock),
    Backend(String),
}

#[derive(Clone, Debug)]
struct UnlockOwner {
    agent_id: AgentId,
    scope: UnlockOwnerScope,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UnlockOwnerScope {
    CurrentInstance,
    AnyInstanceWithAgentId,
}

/// RAII guard for an automatic writer lock. Dropping it releases the active
/// lock and wakes queued waiters so any newly unblocked path-local request can
/// proceed.
#[derive(Debug)]
pub(crate) struct AutoDirLockGuard {
    manager: DirLockManager,
    token: AutoLockToken,
}

#[derive(Debug)]
enum AutoLockToken {
    Memory(DirLockAutoId),
    Filesystem {
        backend: FsLockBackend,
        id: DirLockAutoId,
    },
}

impl Drop for AutoDirLockGuard {
    fn drop(&mut self) {
        self.manager.release_auto(&self.token);
    }
}

impl DirLockManager {
    /// Add one best-effort blocker snapshot without changing lock admission.
    pub(crate) fn annotate_wait_progress(&self, progress: &mut ToolProgress, requested: &str) {
        let blocker = if let Some(backend) = self.fs_backend() {
            backend.wait_blocker(&progress.call_id)
        } else {
            let state = self.inner.state.lock().expect("dir lock state poisoned");
            state
                .waiters
                .iter()
                .position(|waiter| waiter.call_id == progress.call_id)
                .and_then(|pos| state.wait_blocker(pos))
        };
        Self::annotate_blocker(progress, requested, blocker.as_ref());
    }

    /// Reuse the captured admission snapshot for UI-only diagnostics.
    fn annotate_blocker(
        progress: &mut ToolProgress,
        requested: &str,
        blocker: Option<&WaitBlocker>,
    ) {
        if let Some(blocker) = blocker {
            // Reserve space for the contactable owner before requested paths.
            let message =
                format!("waiting for directory lock; blocker snapshot: {blocker}; requested: ");
            let remaining = 4096_usize.saturating_sub(message.len());
            let mut end = remaining.min(requested.len());
            while !requested.is_char_boundary(end) {
                end -= 1;
            }
            progress.message = Some(format!("{message}{}", &requested[..end]));
        } else {
            progress.message = Some(format!("waiting for directory lock: {requested}"));
        }
    }
    /// Reconfigure the directory-lock storage backend.
    pub(crate) fn configure(&self, config: &DirLockConfig) -> Result<(), String> {
        if !config.enable {
            return Ok(());
        }
        let _admission_guard = self.backend_admission_gate();
        match config.backend {
            DirLockBackendConfig::Memory => {
                self.reject_backend_change_with_active_automatic_locks("memory")?;
                #[cfg(test)]
                self.pause_configure_after_active_check_for_test();
                let removed_backend = self
                    .inner
                    .fs_backend
                    .lock()
                    .expect("dir lock backend poisoned")
                    .take();
                if let Some(backend) = removed_backend {
                    let _ = backend.shutdown();
                    self.notify_lock_waiters();
                }
                Ok(())
            }
            DirLockBackendConfig::Filesystem => {
                let requested = config
                    .state_dir
                    .clone()
                    .map(Ok)
                    .unwrap_or_else(default_fs_state_dir)?;
                let current_matches = self
                    .inner
                    .fs_backend
                    .lock()
                    .expect("dir lock backend poisoned")
                    .as_ref()
                    .is_some_and(|backend| backend.state_dir == requested);
                if current_matches {
                    return Ok(());
                }
                self.reject_backend_change_with_active_automatic_locks("filesystem")?;
                #[cfg(test)]
                self.pause_configure_after_active_check_for_test();
                let new_backend = FsLockBackend::initialize(
                    &requested,
                    if config.state_dir.is_some() {
                        StateDirSource::Configured
                    } else {
                        StateDirSource::Default
                    },
                )?;
                let old_backend = self
                    .inner
                    .fs_backend
                    .lock()
                    .expect("dir lock backend poisoned")
                    .replace(new_backend);
                self.clear_memory_locks_and_waiters();
                if let Some(old_backend) = old_backend {
                    let _ = old_backend.shutdown();
                }
                self.notify_lock_waiters();
                let backend = self
                    .inner
                    .fs_backend
                    .lock()
                    .expect("dir lock backend poisoned");
                // ast-grep-ignore: debug-assert-expression-must-not-mutate
                debug_assert!(backend.as_ref().is_some_and(|b| b.state_dir == requested));
                Ok(())
            }
        }
    }

    fn reject_backend_change_with_active_automatic_locks(
        &self,
        requested_backend: &str,
    ) -> Result<(), String> {
        let memory_auto_count = self
            .inner
            .state
            .lock()
            .expect("dir lock state poisoned")
            .automatic
            .len();
        if 0 < memory_auto_count {
            return Err(format!(
                "cannot switch dir_lock backend to {requested_backend} while {memory_auto_count} automatic directory lock(s) are active"
            ));
        }
        if let Some(backend) = self.fs_backend() {
            let fs_auto_count = backend.active_auto_count()?;
            if 0 < fs_auto_count {
                return Err(format!(
                    "cannot switch dir_lock backend to {requested_backend} while {fs_auto_count} filesystem automatic directory lock(s) are active"
                ));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn pause_configure_after_active_check_for_test(&self) {
        if let Some(pause) = self.inner.configure_pause.lock().expect("test hook").take() {
            pause.reached.send(()).expect("configure observer");
            pause.resume.recv().expect("configure resume");
        }
    }

    fn backend_admission_gate(&self) -> MutexGuard<'_, ()> {
        #[cfg(test)]
        if let Some(observer) = self
            .inner
            .observe_admission
            .lock()
            .expect("test hook")
            .take()
        {
            observer.send(()).expect("admission observer");
        }
        self.inner
            .backend_gate
            .lock()
            .expect("dir lock backend gate poisoned")
    }

    fn is_current_fs_backend(&self, backend: &FsLockBackend) -> bool {
        self.inner
            .fs_backend
            .lock()
            .expect("dir lock backend poisoned")
            .as_ref()
            .is_some_and(|current| current.same_instance_as(backend))
    }

    fn fs_backend(&self) -> Option<FsLockBackend> {
        self.inner
            .fs_backend
            .lock()
            .expect("dir lock backend poisoned")
            .clone()
    }

    fn wake_generation(&self) -> DirLockWakeGeneration {
        self.inner
            .state
            .lock()
            .expect("dir lock state poisoned")
            .wake_generation
    }

    fn notify_lock_waiters(&self) {
        self.inner
            .state
            .lock()
            .expect("dir lock state poisoned")
            .record_wake();
        self.inner.changed.notify_all();
    }

    /// Acquire an automatic update lock for one mutating tool invocation.
    pub(crate) fn acquire_auto<F>(
        &self,
        call_id: ToolCallId,
        owner: AgentId,
        dirs: Vec<PathBuf>,
        on_wait: F,
    ) -> Result<AutoDirLockGuard, LockAcquireError>
    where
        F: FnOnce(),
    {
        self.acquire_auto_with_policy(call_id, owner, dirs, on_wait, LockWaitPolicy::default())
    }

    /// Acquire an automatic update lock only while `owner` still holds a manual
    /// lock covering every requested directory.
    pub(crate) fn acquire_auto_if_manual_covers<F>(
        &self,
        call_id: ToolCallId,
        owner: AgentId,
        dirs: Vec<PathBuf>,
        on_wait: F,
    ) -> Result<AutoDirLockGuard, LockAcquireError>
    where
        F: FnOnce(),
    {
        self.acquire_auto_with_policy_and_manual_requirement(
            call_id,
            owner,
            dirs,
            on_wait,
            LockWaitPolicy::default(),
            true,
        )
    }

    fn acquire_auto_with_policy<F>(
        &self,
        call_id: ToolCallId,
        owner: AgentId,
        dirs: Vec<PathBuf>,
        on_wait: F,
        policy: LockWaitPolicy,
    ) -> Result<AutoDirLockGuard, LockAcquireError>
    where
        F: FnOnce(),
    {
        self.acquire_auto_with_policy_and_manual_requirement(
            call_id, owner, dirs, on_wait, policy, false,
        )
    }

    fn acquire_auto_with_policy_and_manual_requirement<F>(
        &self,
        call_id: ToolCallId,
        owner: AgentId,
        dirs: Vec<PathBuf>,
        on_wait: F,
        policy: LockWaitPolicy,
        require_manual_cover: bool,
    ) -> Result<AutoDirLockGuard, LockAcquireError>
    where
        F: FnOnce(),
    {
        let admission_guard = self.backend_admission_gate();
        if let Some(backend) = self.fs_backend() {
            return backend.acquire_auto(
                FsAutoAcquireRequest {
                    manager: self,
                    call_id,
                    agent_id: owner,
                    dirs,
                    require_manual_cover,
                },
                on_wait,
                policy,
                admission_guard,
            );
        }
        let dirs = normalize_lock_dirs(dirs);
        let mut on_wait = Some(on_wait);
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        state.validate_auto(&owner, &dirs, require_manual_cover)?;
        if state.can_grant_now(&owner, &dirs, WaitKind::Automatic) {
            let id = state.add_auto(owner, dirs);
            drop(admission_guard);
            return Ok(AutoDirLockGuard {
                manager: self.clone(),
                token: AutoLockToken::Memory(id),
            });
        }

        let waiter = state.push_waiter(call_id, owner, dirs, WaitKind::Automatic);
        drop(admission_guard);
        drop(state);
        if let Some(on_wait) = on_wait.take() {
            on_wait();
        }
        let mut next_liveness_check = Instant::now() + policy.liveness_interval;
        let mut admission = None;
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        loop {
            let Some(pos) = state.waiters.iter().position(|queued| queued.id == waiter) else {
                return Err(LockAcquireError::Cancelled);
            };
            let queued = &state.waiters[pos];
            if let Err(error) =
                state.validate_auto(&queued.owner, &queued.dirs, require_manual_cover)
            {
                state.waiters.remove(pos);
                state.record_wake();
                self.inner.changed.notify_all();
                return Err(error);
            }
            if state.can_grant_waiter_at(pos) {
                if admission.is_none() {
                    // Configure takes the gate before state. A successful swap
                    // clears memory waiters, so re-find and revalidate under
                    // both.
                    drop(state);
                    admission = Some(self.backend_admission_gate());
                    state = self.inner.state.lock().expect("dir lock state poisoned");
                    continue;
                }
                let queued = state
                    .waiters
                    .remove(pos)
                    .expect("position says waiter exists");
                let id = state.add_auto(queued.owner, queued.dirs);
                state.record_wake();
                self.inner.changed.notify_all();
                return Ok(AutoDirLockGuard {
                    manager: self.clone(),
                    token: AutoLockToken::Memory(id),
                });
            }
            drop(admission.take());
            if !state.has_earlier_overlapping_waiter(pos) {
                let now = Instant::now();
                if next_liveness_check <= now {
                    if let Some(blocker) = state.abandoned_blocker(
                        &queued.owner,
                        &queued.dirs,
                        queued.kind,
                        now,
                        policy.abandoned_after,
                    ) {
                        state
                            .waiters
                            .remove(pos)
                            .expect("position says waiter exists");
                        state.record_wake();
                        self.inner.changed.notify_all();
                        return Err(LockAcquireError::Abandoned(blocker));
                    }
                    next_liveness_check = now + policy.liveness_interval;
                }
            }
            let now = Instant::now();
            if next_liveness_check <= now {
                next_liveness_check = now + policy.liveness_interval;
            }
            let wait_for = next_liveness_check.saturating_duration_since(now);
            let (new_state, _) = self
                .inner
                .changed
                .wait_timeout(state, wait_for)
                .expect("dir lock state poisoned");
            state = new_state;
        }
    }

    /// Acquire and retain a manual lock owned by `owner`.
    #[cfg(test)]
    pub(crate) fn acquire_manual<F>(
        &self,
        call_id: ToolCallId,
        owner: AgentId,
        dir: PathBuf,
        on_wait: F,
    ) -> Result<(), ManualLockAcquireError>
    where
        F: FnOnce(),
    {
        self.acquire_manual_with_policy(call_id, owner, dir, on_wait, LockWaitPolicy::default())
    }

    #[cfg(test)]
    fn acquire_manual_with_policy<F>(
        &self,
        call_id: ToolCallId,
        owner: AgentId,
        dir: PathBuf,
        on_wait: F,
        policy: LockWaitPolicy,
    ) -> Result<(), ManualLockAcquireError>
    where
        F: FnOnce(),
    {
        self.acquire_manual_snapshot(call_id, owner, dir, |_| on_wait(), || {}, (policy, None))
            .map(|_| ())
    }

    /// Take both guards in admission order. Both backends drop the pair
    /// before waiting, then reacquire it before committing a queued grant.
    fn manual_admission(&self) -> (MutexGuard<'_, ()>, MutexGuard<'_, ()>) {
        (self.backend_admission_gate(), self.manual_publication())
    }

    fn manual_publication(&self) -> MutexGuard<'_, ()> {
        self.inner
            .manual_publication
            .lock()
            .expect("manual publication")
    }

    /// Admit a manual request and capture its first blocker atomically.
    fn acquire_manual_snapshot<F>(
        &self,
        call_id: ToolCallId,
        owner: AgentId,
        dir: PathBuf,
        on_wait: F,
        on_grant: impl FnOnce(),
        (policy, lifecycle): (LockWaitPolicy, Option<&ToolLifecycle>),
    ) -> Result<tau_proto::ObservationId, ManualLockAcquireError>
    where
        F: FnOnce(Option<WaitBlocker>),
    {
        if lifecycle.is_some_and(ToolLifecycle::manual_admission_revoked) {
            return Err(ManualLockAcquireError::Cancelled);
        }
        let admission_guard = self.manual_admission();
        if let Some(backend) = self.fs_backend() {
            return backend.acquire_manual(
                FsManualAcquireRequest {
                    ordered: lifecycle
                        .and_then(ToolLifecycle::response_dispatch)
                        .is_some(),
                    lifecycle,
                    manager: self,
                    call_id,
                    agent_id: owner,
                    dir,
                },
                on_wait,
                on_grant,
                policy,
                admission_guard,
            );
        }
        let grant = tau_proto::ObservationId::random();
        let dirs = vec![dir];
        let mut on_wait = Some(on_wait);
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        if lifecycle.is_some_and(ToolLifecycle::manual_admission_revoked) {
            return Err(ManualLockAcquireError::Cancelled);
        }
        if let Some(held_dir) = state.manual_lock_owned_overlapping(&owner, &dirs) {
            return Err(ManualLockAcquireError::AlreadyHeld { dir: held_dir });
        }
        if state.can_grant_now(&owner, &dirs, WaitKind::Manual) {
            state.add_manual(grant, owner, dirs, Instant::now());
            state.record_wake();
            self.inner.changed.notify_all();
            drop(state);
            // Publish the receipt before automatic cleanup can sweep this
            // grant.
            on_grant();
            return Ok(grant);
        }

        let waiter = state.push_waiter(call_id, owner, dirs, WaitKind::Manual);
        let blocker = state.wait_blocker(state.waiters.len() - 1);
        drop(admission_guard);
        drop(state);
        if let Some(on_wait) = on_wait.take() {
            on_wait(blocker);
        }
        let mut next_liveness_check = Instant::now() + policy.liveness_interval;
        let mut admission = None;
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        loop {
            let Some(pos) = state.waiters.iter().position(|queued| queued.id == waiter) else {
                return Err(ManualLockAcquireError::Cancelled);
            };
            if lifecycle.is_some_and(ToolLifecycle::manual_admission_revoked) {
                state.waiters.remove(pos);
                state.record_wake();
                self.inner.changed.notify_all();
                return Err(ManualLockAcquireError::Cancelled);
            }
            if !state.has_earlier_overlapping_waiter(pos) {
                let queued = state.waiters.get(pos).expect("position says waiter exists");
                if let Some(held_dir) =
                    state.manual_lock_owned_overlapping(&queued.owner, &queued.dirs)
                {
                    state
                        .waiters
                        .remove(pos)
                        .expect("position says waiter exists");
                    state.record_wake();
                    self.inner.changed.notify_all();
                    return Err(ManualLockAcquireError::AlreadyHeld { dir: held_dir });
                }
            }
            if state.can_grant_waiter_at(pos) {
                if admission.is_none() {
                    // Like automatic grants, revalidate in gate -> state order.
                    drop(state);
                    admission = Some(self.manual_admission());
                    state = self.inner.state.lock().expect("dir lock state poisoned");
                    continue;
                }
                let queued = state
                    .waiters
                    .remove(pos)
                    .expect("position says waiter exists");
                state.add_manual(grant, queued.owner, queued.dirs, Instant::now());
                state.record_wake();
                self.inner.changed.notify_all();
                drop(state);
                on_grant();
                return Ok(grant);
            }
            drop(admission.take());
            if !state.has_earlier_overlapping_waiter(pos) {
                let queued = state.waiters.get(pos).expect("position says waiter exists");
                let now = Instant::now();
                if next_liveness_check <= now {
                    if let Some(blocker) = state.abandoned_blocker(
                        &queued.owner,
                        &queued.dirs,
                        queued.kind,
                        now,
                        policy.abandoned_after,
                    ) {
                        state
                            .waiters
                            .remove(pos)
                            .expect("position says waiter exists");
                        state.record_wake();
                        self.inner.changed.notify_all();
                        return Err(ManualLockAcquireError::Abandoned(blocker));
                    }
                    next_liveness_check = now + policy.liveness_interval;
                }
            }
            let now = Instant::now();
            if next_liveness_check <= now {
                next_liveness_check = now + policy.liveness_interval;
            }
            let wait_for = next_liveness_check.saturating_duration_since(now);
            let (new_state, _) = self
                .inner
                .changed
                .wait_timeout(state, wait_for)
                .expect("dir lock state poisoned");
            state = new_state;
        }
    }

    /// Validate all unreleased response grants against the current backend.
    pub(crate) fn check_grants(&self, agent: &AgentId, grants: &Grants) -> Result<(), String> {
        let _admission = self.backend_admission_gate();
        if let Some(backend) = self.fs_backend() {
            return backend.check_grants(agent, grants);
        }
        let state = self.inner.state.lock().expect("dir lock state poisoned");
        verify_grants(grants, |path, grant| {
            state
                .manual
                .iter()
                .any(|lock| &lock.owner == agent && lock.dir == path && lock.grant == grant)
        })
    }

    #[cfg(test)]
    /// Release one exact manual lock held by `owner` for `dir`.
    pub(crate) fn unlock_manual(&self, owner: &AgentId, dir: &Path) -> Result<(), String> {
        self.unlock_manual_with_scope(owner, dir, UnlockOwnerScope::CurrentInstance, None)
    }

    fn unlock_and_retire(
        &self,
        tx: &Output,
        caller: &AgentId,
        owner: &UnlockOwner,
        dir: &Path,
    ) -> Result<(), String> {
        let expected = tx
            .dispatch
            .as_ref()
            .and_then(|dispatch| dispatch.grants.get(dir))
            .copied();
        // The backend may already expose a grant whose receipt is still being
        // published. Wait for publication, not admission, and exclude a
        // replacement until the removed grant's receipt is retired.
        #[cfg(test)]
        if let Some(observer) = self.inner.observe_unlock.lock().expect("test hook").take() {
            assert!(matches!(
                self.inner.manual_publication.try_lock(),
                Err(path_std_sync::TryLockError::WouldBlock)
            ));
            observer.send(()).expect("unlock observer");
        }
        let _publication = self.manual_publication();
        self.unlock_manual_with_scope(&owner.agent_id, dir, owner.scope, expected)?;
        #[cfg(test)]
        if let Some(pause) = self
            .inner
            .before_retirement
            .lock()
            .expect("test hook")
            .take()
        {
            pause.reached.send(()).expect("backend removed");
            pause
                .resume
                .recv_timeout(Duration::from_secs(5))
                .expect("replacement admission");
            assert!(matches!(
                self.inner.manual_publication.try_lock(),
                Err(path_std_sync::TryLockError::WouldBlock)
            ));
        }
        if &owner.agent_id == caller
            && let Some(writer) = &tx.grant_writer
        {
            writer.released(tx, dir);
        }
        Ok(())
    }

    fn unlock_manual_with_scope(
        &self,
        owner: &AgentId,
        dir: &Path,
        scope: UnlockOwnerScope,
        expected: Option<tau_proto::ObservationId>,
    ) -> Result<(), String> {
        // Releases must progress during backend reconfiguration. Check the
        // expected grant under the backend's own lock, not the admission gate.
        if let Some(backend) = self.fs_backend() {
            let result = backend.unlock_manual(owner, dir, scope, expected);
            if result.is_ok() {
                self.notify_lock_waiters();
            }
            return result;
        }
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        let Some(pos) = state.manual.iter().position(|lock| {
            &lock.owner == owner && lock.dir == dir && expected.is_none_or(|id| lock.grant == id)
        }) else {
            return Err(format!(
                "agent `{owner}` does not hold a directory lock for {}",
                dir.display()
            ));
        };
        state.manual.remove(pos);
        state.record_wake();
        self.inner.changed.notify_all();
        Ok(())
    }

    fn clear_memory_locks_and_waiters(&self) -> (usize, usize) {
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        let removed = state.manual.len();
        let cancelled = state.waiters.len();
        state.manual.clear();
        state.waiters.clear();
        if removed != 0 || cancelled != 0 {
            state.record_wake();
            self.inner.changed.notify_all();
        }
        (removed, cancelled)
    }

    /// Cancel a queued lock waiter for `call_id`, if one exists.
    pub(crate) fn cancel_waiting_call(&self, call_id: &ToolCallId) -> bool {
        if let Some(backend) = self.fs_backend() {
            let removed = backend.cancel_waiting_call(call_id);
            if removed {
                self.notify_lock_waiters();
            }
            return removed;
        }
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        let before = state.waiters.len();
        state.waiters.retain(|waiter| &waiter.call_id != call_id);
        let removed = state.waiters.len() != before;
        if removed {
            state.record_wake();
            self.inner.changed.notify_all();
        }
        removed
    }

    /// Force-release every manual lock overlapping `dir`, regardless of owner.
    ///
    /// This is used by the user-facing extension action for recovery from stale
    /// or mistaken manual locks. Automatic locks held by running tools are
    /// not touched.
    pub(crate) fn force_unlock_overlapping(
        &self,
        dir: &Path,
    ) -> Result<Vec<ForceUnlockedLock>, String> {
        if let Some(backend) = self.fs_backend() {
            let removed = backend.force_unlock_overlapping(dir)?;
            if !removed.is_empty() {
                self.notify_lock_waiters();
            }
            return Ok(removed);
        }
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        let mut removed = Vec::new();
        state.manual.retain(|lock| {
            let should_remove = paths_overlap(&lock.dir, dir);
            if should_remove {
                removed.push(ForceUnlockedLock {
                    owner: lock.owner.clone(),
                    dir: lock.dir.clone(),
                });
            }
            !should_remove
        });
        if !removed.is_empty() {
            state.record_wake();
            self.inner.changed.notify_all();
        }
        Ok(removed)
    }

    /// Release an agent's manual locks, returning the directories actually
    /// released.
    pub(crate) fn release_agent(&self, owner: &AgentId) -> Vec<PathBuf> {
        let _admission = self.backend_admission_gate();
        if let Some(backend) = self.fs_backend() {
            let (removed, cancelled) = backend.release_agent(owner);
            if !removed.is_empty() || cancelled != 0 {
                self.notify_lock_waiters();
            }
            return removed;
        }
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        let before_waiters = state.waiters.len();
        let removed: Vec<_> = state
            .manual
            .extract_if(.., |lock| &lock.owner == owner)
            .map(|lock| lock.dir)
            .collect();
        state.waiters.retain(|waiter| &waiter.owner != owner);
        if !removed.is_empty() || state.waiters.len() != before_waiters {
            state.record_wake();
            self.inner.changed.notify_all();
        }
        removed
    }

    /// Release all manual locks and cancel queued lock waiters.
    ///
    /// This is the directory-lock shutdown cleanup used before the worker
    /// scheduler is dropped. Running scheduler jobs can be blocked inside
    /// `acquire_auto`/`acquire_manual`; clearing waiters wakes those jobs so
    /// scheduler shutdown can join worker threads deterministically.
    pub(crate) fn shutdown(&self) -> (usize, usize) {
        let _admission = self.backend_admission_gate();
        if let Some(backend) = self.fs_backend() {
            let result = backend.shutdown();
            self.notify_lock_waiters();
            return result;
        }
        self.clear_memory_locks_and_waiters()
    }

    /// Disable directory locking by releasing manual locks and cancelling
    /// queued waiters.
    pub(crate) fn disable(&self) -> (usize, usize) {
        self.shutdown()
    }

    fn release_auto(&self, token: &AutoLockToken) {
        if let AutoLockToken::Filesystem { backend, id } = token {
            backend.release_auto(*id);
            self.notify_lock_waiters();
            return;
        }
        let AutoLockToken::Memory(id) = token else {
            return;
        };
        let mut state = self.inner.state.lock().expect("dir lock state poisoned");
        let before = state.automatic.len();
        state.automatic.retain(|lock| lock.id != *id);
        if state.automatic.len() != before {
            state.mark_auto_released(*id, Instant::now());
            state.record_wake();
            self.inner.changed.notify_all();
        }
    }
}

impl LockState {
    /// Describe one actual admission blocker, preferring a current holder.
    fn active_conflict(
        &self,
        owner: &AgentId,
        dirs: &[PathBuf],
        kind: WaitKind,
        reentry: bool,
    ) -> Option<(&AgentId, BlockerKind, &Path)> {
        for lock in &self.automatic {
            if reentry && &lock.owner == owner && self.manual_covers(owner, &lock.dirs) {
                continue;
            }
            if let Some(dir) = lock
                .dirs
                .iter()
                .find(|active| dirs.iter().any(|dir| paths_overlap(active, dir)))
            {
                return Some((&lock.owner, BlockerKind::Automatic, dir));
            }
        }
        for lock in &self.manual {
            if &lock.owner == owner && (kind == WaitKind::Manual || reentry) {
                continue;
            }
            if dirs.iter().any(|dir| paths_overlap(&lock.dir, dir)) {
                return Some((&lock.owner, BlockerKind::Manual, &lock.dir));
            }
        }
        None
    }

    fn wait_blocker(&self, pos: usize) -> Option<WaitBlocker> {
        let waiter = self.waiters.get(pos)?;
        let owner = &waiter.owner;
        let dirs = &waiter.dirs;
        let kind = waiter.kind;
        let reentry = self.manual_reentry(owner, dirs, kind);
        if let Some((agent, blocker, dir)) = self.active_conflict(owner, dirs, kind, reentry) {
            return Some(WaitBlocker::new(agent, blocker, dir));
        }
        if !reentry {
            for earlier in self.waiters.iter().take(pos) {
                if let Some(dir) = earlier
                    .dirs
                    .iter()
                    .find(|active| dirs.iter().any(|dir| paths_overlap(active, dir)))
                {
                    return Some(WaitBlocker::new(
                        &earlier.owner,
                        BlockerKind::EarlierQueued,
                        dir,
                    ));
                }
            }
        }
        None
    }
    fn record_wake(&mut self) {
        self.wake_generation = self.wake_generation.saturating_next();
    }

    fn push_waiter(
        &mut self,
        call_id: ToolCallId,
        owner: AgentId,
        dirs: Vec<PathBuf>,
        kind: WaitKind,
    ) -> DirLockWaiterId {
        let id = self.next_waiter_id;
        self.next_waiter_id.increment();
        self.waiters.push_back(Waiter {
            id,
            call_id,
            owner,
            dirs,
            kind,
        });
        id
    }

    fn manual_lock_owned_overlapping(&self, owner: &AgentId, dirs: &[PathBuf]) -> Option<PathBuf> {
        self.manual.iter().find_map(|lock| {
            (&lock.owner == owner && dirs.iter().any(|dir| paths_overlap(&lock.dir, dir)))
                .then(|| lock.dir.clone())
        })
    }

    fn first_uncovered_manual_dir(&self, owner: &AgentId, dirs: &[PathBuf]) -> Option<PathBuf> {
        dirs.iter()
            .find(|dir| {
                !self
                    .manual
                    .iter()
                    .any(|lock| &lock.owner == owner && dir.starts_with(&lock.dir))
            })
            .cloned()
    }

    /// Check coverage both at admission and after any change while queued.
    fn validate_auto(
        &self,
        owner: &AgentId,
        dirs: &[PathBuf],
        require_manual_cover: bool,
    ) -> Result<(), LockAcquireError> {
        if self.manual_covers(owner, dirs) {
            return Ok(());
        }
        if require_manual_cover {
            return Err(LockAcquireError::NotCovered);
        }
        if let Some(held_dir) = self.manual_lock_owned_overlapping(owner, dirs)
            && let Some(uncovered_dir) = self.first_uncovered_manual_dir(owner, dirs)
        {
            return Err(LockAcquireError::SelfConflict {
                uncovered_dir,
                held_dir,
            });
        }
        Ok(())
    }

    fn can_grant_now(&self, owner: &AgentId, dirs: &[PathBuf], kind: WaitKind) -> bool {
        let reentry = self.manual_reentry(owner, dirs, kind);
        (reentry || !self.has_overlapping_waiter(dirs))
            && self.active_conflict(owner, dirs, kind, reentry).is_none()
    }

    fn manual_reentry(&self, owner: &AgentId, dirs: &[PathBuf], kind: WaitKind) -> bool {
        kind == WaitKind::Automatic && self.manual_covers(owner, dirs)
    }

    fn manual_covers(&self, owner: &AgentId, dirs: &[PathBuf]) -> bool {
        dirs.iter().all(|dir| {
            self.manual
                .iter()
                .any(|lock| &lock.owner == owner && dir.starts_with(&lock.dir))
        })
    }

    /// Return whether the queued waiter at `pos` can acquire under path-local
    /// FIFO fairness: active locks must not conflict, and earlier waiters only
    /// block requests whose directories overlap.
    fn can_grant_waiter_at(&self, pos: usize) -> bool {
        let Some(waiter) = self.waiters.get(pos) else {
            return false;
        };
        let reentry = self.manual_reentry(&waiter.owner, &waiter.dirs, waiter.kind);
        (reentry || !self.has_earlier_overlapping_waiter(pos))
            && self
                .active_conflict(&waiter.owner, &waiter.dirs, waiter.kind, reentry)
                .is_none()
    }

    fn has_overlapping_waiter(&self, dirs: &[PathBuf]) -> bool {
        self.waiters
            .iter()
            .any(|waiter| dirs_overlap(&waiter.dirs, dirs))
    }

    fn has_earlier_overlapping_waiter(&self, pos: usize) -> bool {
        let Some(waiter) = self.waiters.get(pos) else {
            return false;
        };
        self.waiters
            .iter()
            .take(pos)
            .any(|earlier| dirs_overlap(&earlier.dirs, &waiter.dirs))
    }

    fn abandoned_blocker(
        &self,
        owner: &AgentId,
        dirs: &[PathBuf],
        kind: WaitKind,
        now: Instant,
        abandoned_after: Duration,
    ) -> Option<AbandonedLock> {
        match kind {
            WaitKind::Manual | WaitKind::Automatic => self.manual.iter().find_map(|lock| {
                if &lock.owner == owner || !dirs.iter().any(|dir| paths_overlap(&lock.dir, dir)) {
                    return None;
                }
                if !lock.active_auto_ids.is_empty() {
                    return None;
                }
                let idle_for = now.saturating_duration_since(lock.last_used_at);
                if idle_for < abandoned_after {
                    return None;
                }
                Some(AbandonedLock {
                    owner: lock.owner.clone(),
                    dir: lock.dir.clone(),
                    held_for: now.saturating_duration_since(lock.acquired_at),
                    idle_for,
                })
            }),
        }
    }

    fn add_manual(
        &mut self,
        grant: tau_proto::ObservationId,
        owner: AgentId,
        dirs: Vec<PathBuf>,
        now: Instant,
    ) {
        for dir in dirs {
            // ast-grep-ignore: debug-assert-expression-must-not-mutate
            debug_assert!(
                self.manual
                    .iter()
                    .all(|lock| lock.owner != owner || !paths_overlap(&lock.dir, &dir))
            );
            self.manual.push(ManualLock {
                grant,
                owner: owner.clone(),
                dir,
                acquired_at: now,
                last_used_at: now,
                active_auto_ids: Vec::new(),
            });
        }
    }

    fn add_auto(&mut self, owner: AgentId, dirs: Vec<PathBuf>) -> DirLockAutoId {
        let id = self.next_auto_id;
        self.next_auto_id.increment();
        self.automatic.push(AutomaticLock { id, owner, dirs });
        self.mark_auto_acquired(id, Instant::now());
        id
    }

    fn mark_auto_acquired(&mut self, id: DirLockAutoId, now: Instant) {
        let Some(lock) = self.automatic.iter().find(|lock| lock.id == id) else {
            return;
        };
        for manual in &mut self.manual {
            if manual.owner == lock.owner
                && lock.dirs.iter().any(|dir| dir.starts_with(&manual.dir))
                && !manual.active_auto_ids.contains(&id)
            {
                manual.last_used_at = now;
                manual.active_auto_ids.push(id);
            }
        }
    }

    fn mark_auto_released(&mut self, id: DirLockAutoId, now: Instant) {
        for manual in &mut self.manual {
            let before = manual.active_auto_ids.len();
            manual.active_auto_ids.retain(|active_id| *active_id != id);
            if manual.active_auto_ids.len() != before {
                manual.last_used_at = now;
            }
        }
    }
}

/// Handle the agent-visible `dir_lock` tool and stream any waiting progress
/// before the lock is granted.
pub(crate) fn dispatch_dir_lock_tool(
    invoke: ToolStarted,
    manager: &DirLockManager,
    enabled: bool,
    tx: &Output,
    lifecycle: ToolLifecycle,
) {
    if !enabled {
        send_event(
            tx,
            tool_error(
                &invoke,
                "dir_lock is disabled; set ext-shell config `dir_lock.enable` to true to use it"
                    .to_owned(),
                None,
            ),
        );
        return;
    }
    if invoke.agent_id.is_empty() {
        send_event(
            tx,
            tool_error(
                &invoke,
                "dir_lock requires a non-empty tool owner agent_id".to_owned(),
                None,
            ),
        );
        return;
    }

    let request = match DirLockToolRequest::parse(&invoke) {
        Ok(request) => request,
        Err(error) => {
            send_event(tx, *error);
            return;
        }
    };

    match request.command {
        DirLockCommand::Update => {
            dispatch_dir_lock_update(invoke, manager, tx, request, lifecycle);
        }
        DirLockCommand::Unlock => dispatch_dir_lock_unlock(invoke, manager, tx, request),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirLockCommand {
    Update,
    Unlock,
}

impl DirLockCommand {
    fn as_str(self) -> &'static str {
        match self {
            Self::Update => "update",
            Self::Unlock => "unlock",
        }
    }
}

impl std::str::FromStr for DirLockCommand {
    type Err = ();

    fn from_str(command: &str) -> Result<Self, Self::Err> {
        match command {
            "update" => Ok(Self::Update),
            "unlock" => Ok(Self::Unlock),
            _ => Err(()),
        }
    }
}

struct DirLockToolRequest {
    command: DirLockCommand,
    input_directory: String,
    dir: PathBuf,
}

impl DirLockToolRequest {
    fn parse(invoke: &ToolStarted) -> Result<Self, Box<Event>> {
        let command = argument_text(&invoke.arguments, "command")
            .map_err(|message| Box::new(tool_error(invoke, message, None)))?;
        let input_directory = argument_text(&invoke.arguments, "directory")
            .map_err(|message| Box::new(tool_error(invoke, message, None)))?;
        let dir = canonical_existing_dir(Path::new(&input_directory)).map_err(|message| {
            Box::new(tool_error_with_args(
                invoke,
                message,
                None,
                Some(input_directory.clone()),
            ))
        })?;
        let command = command
            .parse::<DirLockCommand>()
            .map_err(|()| Box::new(invalid_dir_lock_command_error(invoke, &command, &dir)))?;

        Ok(Self {
            command,
            input_directory,
            dir,
        })
    }
}

fn verify_grants(
    grants: &Grants,
    valid: impl Fn(&Path, tau_proto::ObservationId) -> bool,
) -> Result<(), String> {
    for (path, id) in grants {
        if !valid(path, *id) {
            return Err(format!(
                "Directory lock lost or replaced: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn dispatch_dir_lock_update(
    invoke: ToolStarted,
    manager: &DirLockManager,
    tx: &Output,
    request: DirLockToolRequest,
    lifecycle: ToolLifecycle,
) {
    let (wait_progress, requested) =
        waiting_progress(&invoke, std::slice::from_ref(&request.dir), None);
    let wait_tx = tx.clone();
    let wait_manager = manager.clone();
    let wait_call_id = invoke.call_id.clone();
    let wait_lifecycle = lifecycle.clone();
    let capacity = match tx.reserve_output_capacity() {
        Ok(capacity) => capacity,
        Err(error) => {
            send_event(
                tx,
                backend_error_event(&invoke, "update", &request.dir, error.to_string()),
            );
            return;
        }
    };
    let output_call_id = invoke.call_id.clone();
    let output_tool_name = invoke.tool_name.clone();
    #[cfg(test)]
    lifecycle.test_pause_before_lock_waiter_registration();
    let acquire_result = std::thread::scope(|scope| {
        manager.acquire_manual_snapshot(
            invoke.call_id.clone(),
            invoke.agent_id.clone(),
            request.dir.clone(),
            move |blocker| {
                if wait_lifecycle.manual_admission_revoked() {
                    wait_manager.cancel_waiting_call(&wait_call_id);
                    return;
                }
                let mut wait_progress = wait_progress;
                DirLockManager::annotate_blocker(&mut wait_progress, &requested, blocker.as_ref());
                let text = blocker.as_ref().map_or_else(
                    || "status: waiting\nblocker_snapshot: unavailable".to_owned(),
                    WaitBlocker::render,
                );
                let report = tau_proto::ToolOutputReport {
                    call_id: output_call_id,
                    tool_name: output_tool_name,
                    sequence: 0,
                    text,
                    omitted_bytes: 0,
                };
                // The scoped publisher owns one bounded report. It cannot delay
                // acquisition, and scope exit joins it before any terminal
                // report.
                let output = wait_tx.clone();
                scope.spawn(move || wait_output::publish(&output, capacity, report));
                let _ = wait_tx.report_tool_progress(wait_progress);
                if wait_lifecycle.effect_cancel_requested() {
                    wait_manager.cancel_waiting_call(&wait_call_id);
                }
            },
            || {
                if let Some(writer) = &tx.grant_writer {
                    writer.acquired(tx, &request.dir);
                }
            },
            (LockWaitPolicy::default(), Some(&lifecycle)),
        )
    });

    match acquire_result {
        Ok(grant) => {
            send_dir_lock_result(
                &invoke,
                tx,
                &request,
                Change::Acquired(request.dir.clone(), grant),
            );
        }
        Err(ManualLockAcquireError::Cancelled) => send_event(tx, cancelled_event(invoke)),
        Err(ManualLockAcquireError::AlreadyHeld { dir: held_dir }) => {
            send_duplicate_dir_lock_error(&invoke, tx, &request.dir, &held_dir);
        }
        Err(ManualLockAcquireError::Abandoned(lock)) => {
            send_abandoned_dir_lock_error(&invoke, tx, "update", &lock);
        }
        Err(ManualLockAcquireError::Backend(message)) => {
            send_event(
                tx,
                backend_error_event(&invoke, "update", &request.dir, message),
            );
        }
    }
}

fn dispatch_dir_lock_unlock(
    invoke: ToolStarted,
    manager: &DirLockManager,
    tx: &Output,
    request: DirLockToolRequest,
) {
    let owner = match dir_lock_unlock_owner(&invoke, &request.dir) {
        Ok(owner) => owner,
        Err(error) => {
            send_event(tx, *error);
            return;
        }
    };

    match manager.unlock_and_retire(tx, &invoke.agent_id, &owner, &request.dir) {
        Ok(()) => {
            send_dir_lock_result(&invoke, tx, &request, Change::Released(request.dir.clone()));
        }
        Err(message) => send_event(
            tx,
            tool_error_with_args(
                &invoke,
                message,
                None,
                Some(dir_lock_display_args("unlock", &request.dir)),
            ),
        ),
    }
}

fn backend_error_event(invoke: &ToolStarted, command: &str, dir: &Path, message: String) -> Event {
    classified_tool_error_with_args(
        invoke,
        "dir_lock_backend_error".to_owned(),
        Some(tau_proto::ToolOutput::new().body(format!(
                "Directory lock backend failed: {message}\n\nThe requested mutating operation was not run."
            )).into_cbor().expect("valid lock backend diagnostic")),
        Some(dir_lock_display_args(command, dir)),
    )
}

fn dir_lock_unlock_owner(invoke: &ToolStarted, dir: &Path) -> Result<UnlockOwner, Box<Event>> {
    let owner_arg =
        optional_argument_text(&invoke.arguments, "owner_agent_id").map_err(|message| {
            Box::new(tool_error_with_args(
                invoke,
                message,
                None,
                Some(dir_lock_display_args("unlock", dir)),
            ))
        })?;

    match owner_arg.as_deref() {
        Some(owner) => owner
            .parse::<AgentId>()
            .map_err(|error| {
                Box::new(tool_error_with_args(
                    invoke,
                    format!("invalid owner_agent_id `{owner}`: {error}"),
                    None,
                    Some(dir_lock_display_args("unlock", dir)),
                ))
            })
            .map(|agent_id| UnlockOwner {
                agent_id,
                scope: UnlockOwnerScope::AnyInstanceWithAgentId,
            }),
        None => Ok(UnlockOwner {
            agent_id: invoke.agent_id.clone(),
            scope: UnlockOwnerScope::CurrentInstance,
        }),
    }
}

fn send_dir_lock_result(
    invoke: &ToolStarted,
    tx: &Output,
    request: &DirLockToolRequest,
    change: Change,
) {
    let result = tool_result(
        invoke,
        dir_lock_result_value(&request.input_directory, &request.dir),
        dir_lock_display(request.command.as_str(), &request.dir),
    );
    if tx.report_tool_terminal(result).is_ok()
        && let Some(dispatch) = &tx.dispatch
    {
        dispatch.succeeded(change);
    }
}

fn send_duplicate_dir_lock_error(
    invoke: &ToolStarted,
    tx: &Output,
    requested_dir: &Path,
    held_dir: &Path,
) {
    send_event(
        tx,
        classified_tool_error_with_args(
            invoke,
            DUPLICATE_LOCK_ERROR.to_owned(),
            Some(lock_conflict_details(held_dir, None)),
            Some(dir_lock_display_args("update", requested_dir)),
        ),
    );
}

fn send_abandoned_dir_lock_error(
    invoke: &ToolStarted,
    tx: &Output,
    command: &str,
    lock: &AbandonedLock,
) {
    send_event(
        tx,
        classified_tool_error_with_args(
            invoke,
            lock.message(),
            Some(lock.details()),
            Some(dir_lock_display_args(command, &lock.dir)),
        ),
    );
}

fn invalid_dir_lock_command_error(invoke: &ToolStarted, command: &str, dir: &Path) -> Event {
    tool_error_with_args(
        invoke,
        "argument `command` must be `update` or `unlock`".to_owned(),
        None,
        Some(dir_lock_display_args(command, dir)),
    )
}

/// Return the canonical update-lock directories for a mutating ext-shell tool.
pub(crate) fn automatic_lock_dirs_for_tool_in_dir(
    tool_name: &str,
    arguments: &CborValue,
    cwd: &Path,
) -> Result<Vec<PathBuf>, ToolFailure> {
    match tool_name {
        EDIT_TOOL_NAME | WRITE_TOOL_NAME => {
            let path = argument_text(arguments, "path").map_err(ToolFailure::from)?;
            Ok(vec![canonical_write_lock_dir(Path::new(&path))?])
        }
        REPLACE_TOOL_NAME => {
            let path = path_crate_tools::replace::replace_lock_path(arguments)?;
            canonical_existing_file_parent(&path)
                .map(|parent| vec![parent])
                .map_err(|_| ToolFailure::new("file could not be read"))
        }
        SHELL_TOOL_NAME | GPT_SHELL_TOOL_NAME => {
            let surface = path_crate_tools::ShellSurface::for_tool_name(tool_name)
                .expect("matched shell tool has a known surface");
            Ok(vec![canonical_shell_cwd(surface, arguments)?])
        }
        APPLY_PATCH_TOOL_NAME => Ok(path_crate_tools::apply_patch::lock_directories_in_dir(
            arguments, cwd,
        )?),
        _ => Err(ToolFailure::new(format!(
            "tool `{tool_name}` does not use automatic directory locks"
        ))),
    }
}

/// Build a [replacement status line](ToolUseState#tool-status-line-guidelines)
/// and separate bounded directory text for the blocker diagnostic.
pub(crate) fn waiting_progress(
    invoke: &ToolStarted,
    dirs: &[PathBuf],
    shell_command_mode: Option<path_crate_tools::shell::ShellCommandMode>,
) -> (ToolProgress, String) {
    const MAX_WAIT_DISPLAY_BYTES: usize = 4096;
    let dirs_display = bounded_dirs_display(dirs, MAX_WAIT_DISPLAY_BYTES);
    let mut display = match shell_command_mode {
        Some(mode) => path_crate_tools::shell::bounded_lock_wait_display(
            path_crate_tools::ShellSurface::for_tool_name(invoke.tool_name.as_str())
                .expect("shell lock waits have a known shell surface"),
            &invoke.arguments,
            mode,
            MAX_WAIT_DISPLAY_BYTES,
        ),
        None => ToolUseState::default(),
    };
    display.args = dirs_display.clone();
    display.info_chips.push("dir lock".to_owned());
    display.status = ToolUseStatus::InProgress;
    display.status_text = "waiting".to_owned();

    let progress = ToolProgress {
        call_id: invoke.call_id.clone(),
        tool_name: invoke.tool_name.clone(),
        message: None,
        progress: None,
        display: Some(display),
    };
    #[cfg(test)]
    ownership_probe::record_wait_snapshot(
        &invoke.call_id,
        retained_wait_text_bytes(&progress) + dirs_display.len(),
    );
    (progress, dirs_display)
}

/// Format directory paths directly into one bounded UTF-8 wait label.
pub(crate) fn bounded_dirs_display(dirs: &[PathBuf], max_bytes: usize) -> String {
    struct BoundedText {
        text: String,
        limit: usize,
        truncated: bool,
    }

    impl std::fmt::Write for BoundedText {
        fn write_str(&mut self, value: &str) -> std::fmt::Result {
            let remaining = self.limit.saturating_sub(self.text.len());
            if value.len() <= remaining {
                self.text.push_str(value);
                return Ok(());
            }
            let mut end = remaining.min(value.len());
            while !value.is_char_boundary(end) {
                end = end.saturating_sub(1);
            }
            self.text.push_str(&value[..end]);
            self.truncated = true;
            Err(std::fmt::Error)
        }
    }

    let mut output = BoundedText {
        text: String::with_capacity(max_bytes),
        limit: max_bytes.saturating_sub(3),
        truncated: false,
    };
    for (index, dir) in dirs.iter().enumerate() {
        if index != 0 && output.write_str(", ").is_err() {
            break;
        }
        if write!(&mut output, "{}", dir.display()).is_err() {
            break;
        }
    }
    if output.truncated {
        output.text.push_str("...");
    }
    output.text
}

#[cfg(test)]
fn retained_wait_text_bytes(progress: &ToolProgress) -> usize {
    let message = progress.message.as_ref().map_or(0, String::len);
    let Some(display) = &progress.display else {
        return message;
    };
    message
        + display.args.len()
        + display.payload.as_ref().map_or(0, |payload| match payload {
            ToolUsePayload::Text { text } => text.len(),
            _ => 0,
        })
}
/// Canonicalize `path` as an existing directory.
pub(crate) fn canonical_existing_dir(path: &Path) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|error| format!("directory {} does not exist: {error}", path.display()))?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|error| format!("failed to stat directory {}: {error}", canonical.display()))?;
    if !metadata.is_dir() {
        return Err(format!("{} is not a directory", canonical.display()));
    }
    Ok(canonical)
}

/// Canonical write-target lock directory, following the final symlink chain
/// when the destination path is already a symlink. Missing parents lock the
/// deepest existing ancestor so `edit` can keep creating parent directories
/// safely.
pub(crate) fn canonical_write_lock_dir(path: &Path) -> Result<PathBuf, ToolFailure> {
    let lock_path = path_crate_tools::world::final_write_path(path).map_err(|error| {
        ToolFailure::from(format!("failed to resolve {}: {error}", path.display()))
            .with_args(path.display().to_string())
    })?;
    let parent = lock_path.parent().ok_or_else(|| {
        ToolFailure::from(format!(
            "path {} has no parent directory",
            lock_path.display()
        ))
        .with_args(path.display().to_string())
    })?;
    canonical_deepest_existing_ancestor(parent)
        .map_err(|message| ToolFailure::from(message).with_args(path.display().to_string()))
}

/// Canonical parent directory for an existing file, following symlinks to the
/// actual file that will be modified by `edit`.
pub(crate) fn canonical_existing_file_parent(path: &Path) -> Result<PathBuf, ToolFailure> {
    let canonical = path.canonicalize().map_err(|error| {
        ToolFailure::from(format!("file {} does not exist: {error}", path.display()))
            .with_args(path.display().to_string())
    })?;
    let metadata = std::fs::metadata(&canonical).map_err(|error| {
        ToolFailure::from(format!(
            "failed to stat file {}: {error}",
            canonical.display()
        ))
        .with_args(path.display().to_string())
    })?;
    if metadata.is_dir() {
        return Err(ToolFailure::from(format!(
            "{} is a directory, not a file",
            canonical.display()
        ))
        .with_args(path.display().to_string()));
    }
    canonical.parent().map(Path::to_path_buf).ok_or_else(|| {
        ToolFailure::from(format!(
            "file {} has no parent directory",
            canonical.display()
        ))
        .with_args(path.display().to_string())
    })
}

/// Canonical lock directory for an apply_patch in-place update.
///
/// Existing final symlinks are followed because `fs::write` updates their
/// target. Missing files and directories lock the canonical requested parent so
/// apply_patch can preserve its normal partial-failure behavior.
pub(crate) fn canonical_update_lock_dir(path: &Path) -> Result<PathBuf, ToolFailure> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => canonical_existing_file_parent(path),
        Ok(_) => canonical_path_parent(path),
        Err(error) if error.kind() == path_std_io::ErrorKind::NotFound => {
            canonical_path_parent(path)
        }
        Err(error) => Err(ToolFailure::from(format!(
            "failed to stat file {}: {error}",
            path.display()
        ))
        .with_args(path.display().to_string())),
    }
}

/// Canonical parent for a path whose final component may be removed or
/// replaced without following a final symlink.
pub(crate) fn canonical_path_parent(path: &Path) -> Result<PathBuf, ToolFailure> {
    let abs = absolute_path(path).map_err(|error| {
        ToolFailure::from(format!("failed to resolve {}: {error}", path.display()))
            .with_args(path.display().to_string())
    })?;
    let parent = abs.parent().ok_or_else(|| {
        ToolFailure::from(format!("path {} has no parent directory", abs.display()))
            .with_args(path.display().to_string())
    })?;
    canonical_existing_dir(parent)
        .map_err(|message| ToolFailure::from(message).with_args(path.display().to_string()))
}

/// Canonical lock directory selected by a shell surface's call-local directory
/// argument.
pub(crate) fn canonical_shell_cwd(
    surface: crate::tools::ShellSurface,
    arguments: &CborValue,
) -> Result<PathBuf, ToolFailure> {
    let field = surface.directory_argument();
    let cwd =
        crate::argument::optional_argument_text(arguments, field).map_err(ToolFailure::from)?;
    let display_arg = cwd.clone().unwrap_or_else(|| ".".to_owned());
    let path = cwd
        .as_deref()
        .map(Path::new)
        .unwrap_or_else(|| Path::new("."));
    canonical_existing_dir(path)
        .map_err(|message| ToolFailure::from(message).with_args(display_arg))
}

/// Convert a possibly relative path to an absolute path without requiring the
/// final component to exist.
fn absolute_path(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir().map(|cwd| cwd.join(path))
    }
}

fn canonical_deepest_existing_ancestor(path: &Path) -> Result<PathBuf, String> {
    let mut candidate = path.to_path_buf();
    loop {
        match canonical_existing_dir(&candidate) {
            Ok(dir) => return Ok(dir),
            Err(_) => {
                if !candidate.pop() {
                    return Err(format!(
                        "no existing ancestor directory for {}",
                        path.display()
                    ));
                }
            }
        }
    }
}

pub(crate) fn normalize_lock_dirs(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });
    dirs.dedup();
    let mut normalized: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if !normalized.iter().any(|existing| dir.starts_with(existing)) {
            normalized.push(dir);
        }
    }
    normalized
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn dirs_overlap(a: &[PathBuf], b: &[PathBuf]) -> bool {
    a.iter()
        .any(|a_dir| b.iter().any(|b_dir| paths_overlap(a_dir, b_dir)))
}

fn dir_lock_result_value(input_directory: &str, canonical_dir: &Path) -> CborValue {
    let canonical_directory = canonical_dir.display().to_string();
    let mut entries = Vec::new();
    if canonical_directory != input_directory {
        entries.push((
            CborValue::Text("canonical_directory".to_owned()),
            CborValue::Text(canonical_directory),
        ));
    }
    CborValue::Map(entries)
}

fn dir_lock_display_args(command: &str, dir: &Path) -> String {
    format!("{command} {}", dir.display())
}

fn dir_lock_display(command: &str, dir: &Path) -> ToolUseState {
    ok_display(dir_lock_display_args(command, dir))
}

fn tool_result(invoke: &ToolStarted, result: CborValue, display: ToolUseState) -> Event {
    Event::ToolResult(ToolResult {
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
    })
}

fn tool_error(invoke: &ToolStarted, message: String, details: Option<CborValue>) -> Event {
    tool_error_with_args(invoke, message, details, None)
}

fn tool_error_with_args(
    invoke: &ToolStarted,
    message: String,
    details: Option<CborValue>,
    args: Option<String>,
) -> Event {
    let mut failure = ToolFailure::new(message);
    if let Some(details) = details {
        failure = failure.with_details(details);
    }
    lock_failure_event(
        invoke,
        failure.message,
        failure.details.map(|details| *details),
        args,
        crate::tools::compact_label(&failure.display.status_text),
    )
}

/// Publish already classified lock failures without replacing their identities.
fn classified_tool_error_with_args(
    invoke: &ToolStarted,
    message: String,
    details: Option<CborValue>,
    args: Option<String>,
) -> Event {
    // A canonical lock error identifier is more useful than "dir_lock failed".
    lock_failure_event(invoke, message, details, args, String::new())
}

fn lock_failure_event(
    invoke: &ToolStarted,
    message: String,
    details: Option<CborValue>,
    args: Option<String>,
    status_text: String,
) -> Event {
    Event::ToolError(ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: invoke.call_id.clone(),
        tool_name: invoke.tool_name.clone(),
        tool_type: ToolType::Function,
        message,
        details,
        display: Some(ToolUseState {
            args: args.unwrap_or_default(),
            status: ToolUseStatus::Error,
            status_text,
            ..Default::default()
        }),
        originator: invoke.originator.clone(),
    })
}

fn cancelled_event(invoke: ToolStarted) -> Event {
    Event::ToolCancelled(ToolCancelled {
        output: None,
        captured_output: None,
        presentation: Default::default(),
        call_id: invoke.call_id,
        tool_name: invoke.tool_name,
        tool_type: ToolType::Function,
        display: None,
    })
}

fn send_event(tx: &Output, event: Event) {
    let _ = tx.report_tool_terminal(event);
}

#[cfg(test)]
mod tests;
