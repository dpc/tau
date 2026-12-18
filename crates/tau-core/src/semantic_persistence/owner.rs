//! Persistence owner, typed registry, and failure-atomic admission.

#![expect(
    dead_code,
    reason = "store migration in this change consumes the complete staged API"
)]

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};
use std::{fmt, mem, thread};

use super::backend::{FilesystemBackend, PersistenceBackend};
use super::capacity::PersistenceCapacity;
use super::identity::{LeaseIdentity, PersistenceGeneration, PersistenceLease, StreamIdentity};
use super::preparation::{
    PreparationResult, PreparedAgentStream, PreparedSessionStreams, SessionPreparationMode,
    WorkerCommand,
};
use super::worker::{
    FrameJob, StagedFrameKind, StreamLifecycle, worker_internal_charge, worker_main,
};

static NEXT_OWNER_EPOCH: AtomicU64 = AtomicU64::new(1);

/// One agent's pending drain. If its completion is lost, final shutdown can
/// adopt the store's original lease without inferring that it unlocked.
#[must_use]
pub struct PendingAgentRelease {
    /// Exact store generation selected at the admission cut.
    lease: PersistenceLease,
    /// Worker drain shared with the synchronous lifecycle operations.
    drain: PendingStreamRelease,
}

impl PendingAgentRelease {
    /// Waits off-loop for physical release. Registry ownership stays with the
    /// store until it consumes the proof or adopts the generation at shutdown.
    pub fn wait(self) -> Result<ReleasedAgent, PersistenceAdmissionError> {
        self.drain.wait()?;
        Ok(ReleasedAgent(self.lease))
    }
}

/// Evidence that the persistence worker released one exact agent generation.
pub struct ReleasedAgent(pub(crate) PersistenceLease);

impl ReleasedAgent {
    /// Dispose of the reserved identity only at the matching store handoff.
    pub(crate) fn finalize(&self) -> Result<(), PersistenceAdmissionError> {
        let identity = &self.0.identity;
        let shared = identity
            .shared
            .upgrade()
            .ok_or(PersistenceAdmissionError::Unavailable)?;
        finalize_released(&shared, std::slice::from_ref(identity), true)
    }
}

#[derive(Eq, PartialEq)]
enum ReleaseMode {
    Ordinary,
    Shutdown,
    Maintenance,
    AgentRetirement,
}

struct PendingStreamRelease {
    /// Registry that owns these exact closing generations.
    shared: Arc<Shared>,
    /// Only the filesystem worker can certify successful drain.
    receive: mpsc::Receiver<Result<(), PersistenceAdmissionError>>,
    /// Original deadline, including time spent in the command queue.
    deadline: Instant,
    /// Complete set closed in one admission cut.
    identities: Vec<Arc<LeaseIdentity>>,
    /// Maintenance retains released identities until its claim finishes.
    finalize: bool,
}

impl PendingStreamRelease {
    /// Waits off-loop for the original deadline and finalizes only a proven
    /// release.
    fn wait(self) -> Result<(), PersistenceAdmissionError> {
        self.receive
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| {
                PersistenceAdmissionError::Lifecycle("release deadline elapsed".to_owned())
            })??;
        if self.finalize {
            finalize_released(&self.shared, &self.identities, false)?;
        }
        Ok(())
    }
}

fn finalize_released(
    shared: &Shared,
    identities: &[Arc<LeaseIdentity>],
    individual: bool,
) -> Result<(), PersistenceAdmissionError> {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    for identity in identities {
        state
            .streams
            .get(&identity.stream)
            .filter(|stream| {
                stream.generation == identity.generation
                    && stream.lifecycle == StreamLifecycle::Released
                    && stream.individual_retirement == individual
            })
            .ok_or(PersistenceAdmissionError::StaleLease)?;
    }
    for identity in identities {
        let registered = state
            .streams
            .remove(&identity.stream)
            .expect("finalized release was prevalidated");
        state.ledger.streams -= 1;
        state.ledger.bytes = state
            .ledger
            .bytes
            .checked_sub(registered.registry_charge)
            .expect("final release charge exists");
    }
    report_capacity_recovered(shared, &mut state);
    Ok(())
}

/// Positive owner-local FIFO identity assigned to one admitted frame.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct FrameAdmissionToken(u64);

impl FrameAdmissionToken {
    /// First identity allocated by a newly created persistence owner.
    const FIRST: Self = Self(1);

    /// Advances the allocation cursor while preserving the existing exhaustion
    /// policy.
    fn checked_successor(self) -> Self {
        Self(self.0.checked_add(1).expect("global frame token exhausted"))
    }
}

/// Admission failure returned before canonical acceptance changes any live
/// fact.
#[derive(Debug)]
pub enum PersistenceAdmissionError {
    /// The exact aggregate frame or byte boundary is full.
    Full,
    /// The worker exited or the owner is shutting down.
    Unavailable,
    /// The lease no longer names the prepared generation.
    StaleLease,
    /// The stream has not completed explicit preparation.
    NotPrepared,
    /// Explicit existing-stream preparation found no canonical journal.
    StreamNotFound,
    /// Another owner holds the historical writer lock.
    StreamLocked,
    /// The stream is poisoned after rollback could not be proven.
    Poisoned,
    /// The stream failed non-destructive first creation.
    CreationFailed,
    /// Startup or storage authority explicitly denied access to a stream.
    PermissionDenied(String),
    /// A synchronous lifecycle operation failed.
    Lifecycle(String),
}

/// Typed asynchronous persistence failure classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PersistenceFailureKind {
    /// An optional session timer clock could not be recorded or consumed.
    TimerClock,
    /// Stream path or file creation/open failed.
    Open,
    /// Exclusive stream lock acquisition failed.
    Lock,
    /// Authoritative frame write failed but rollback was proven.
    Write,
    /// Exact EOF rollback could not be proven.
    Rollback,
    /// Non-destructive new-agent creation found a pre-existing canonical path.
    Collision,
    /// A prior terminal failure discarded a later same-generation frame.
    GenerationFailed,
    /// Journal or checkpoint durability synchronization failed.
    Sync,
    /// The unique worker exited and invalidated every generation.
    WorkerExit,
}

/// Test-only result of waiting for all currently admitted durability debt.
#[cfg(any(test, feature = "test-persistence"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub enum DurabilityBarrierOutcome {
    /// Every accepted frame became fully durable.
    Durable,
    /// The fixed caller deadline expired while durability work remained.
    DeadlineExpired,
    /// The owner or worker was unavailable or reported a durability failure.
    UnavailableOrFailed,
}

/// Capacity boundary which rejected one nonblocking semantic publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PersistenceCapacityLimit {
    /// The retained authoritative-frame count reached its configured limit.
    Frames,
    /// The aggregate retained-byte ledger lacked the requested bytes.
    Bytes,
    /// The prepared-stream count reached its configured limit.
    Streams,
    /// A deterministic test injected the same pre-publication rejection.
    Injected,
}

/// Content-free exact persistence resource totals at an operational transition.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PersistenceUsage {
    /// Staged, queued, and in-flight authoritative frames.
    pub frames: usize,
    /// Aggregate retained bytes, including registry and durability debt.
    pub bytes: usize,
    /// Registered stream generations.
    pub streams: usize,
}

/// One edge-triggered capacity-pressure observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PersistenceCapacityPressure {
    /// Capacity boundary which rejected publication.
    pub limit: PersistenceCapacityLimit,
    /// Exact resource totals at rejection.
    pub usage: PersistenceUsage,
}

/// Drained content-free operational state from the persistence owner.
#[derive(Default)]
pub struct PersistenceOperationalStatus {
    /// At least one complete-written agent frontier advanced since the drain.
    pub agent_history_readable: bool,
    /// Exact resource totals at the drain cut.
    pub usage: PersistenceUsage,
    /// Bounded asynchronous worker failures since the previous drain.
    pub failures: Vec<PersistenceFailure>,
    /// First capacity-full transition since the previous recovery.
    pub capacity_full: Option<PersistenceCapacityPressure>,
    /// Exact totals after capacity became available again.
    pub recovered: Option<PersistenceUsage>,
    /// Exact totals after the previously pressured frame FIFO fully drained.
    pub drained: Option<PersistenceUsage>,
}

/// Bounded content-free asynchronous persistence failure.
#[derive(Clone)]
pub struct PersistenceFailure {
    /// Exact stream capability, absent only for whole-owner worker exit.
    identity: Option<Arc<LeaseIdentity>>,
    /// Stable failure classification.
    kind: PersistenceFailureKind,
}

impl PersistenceFailure {
    /// Returns the affected stream, when the failure is stream-local.
    #[must_use]
    pub fn stream(&self) -> Option<&StreamIdentity> {
        self.identity.as_ref().map(|identity| &identity.stream)
    }

    /// Returns the affected generation, when the failure is stream-local.
    #[must_use]
    pub fn generation(&self) -> Option<PersistenceGeneration> {
        self.identity.as_ref().map(|identity| identity.generation)
    }

    /// Returns the typed failure classification.
    #[must_use]
    pub const fn kind(&self) -> PersistenceFailureKind {
        self.kind
    }
}

impl fmt::Display for PersistenceAdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => formatter.write_str("semantic persistence admission is full"),
            Self::Unavailable => formatter.write_str("semantic persistence is unavailable"),
            Self::StaleLease => formatter.write_str("semantic persistence lease is stale"),
            Self::NotPrepared => formatter.write_str("semantic persistence stream is not prepared"),
            Self::StreamLocked => formatter.write_str("historical agent writer is locked"),
            Self::StreamNotFound => {
                formatter.write_str("semantic persistence stream was not found")
            }
            Self::Poisoned => formatter.write_str("semantic persistence stream is poisoned"),
            Self::CreationFailed => {
                formatter.write_str("semantic persistence stream creation failed")
            }
            Self::PermissionDenied(message) => formatter.write_str(message),
            Self::Lifecycle(message) => {
                write!(
                    formatter,
                    "semantic persistence lifecycle operation failed: {message}"
                )
            }
        }
    }
}

impl std::error::Error for PersistenceAdmissionError {}

/// Conservative typed accounting for everything one append can retain.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RetentionCharge {
    /// Encoded frame vector capacity plus its length prefix.
    pub(crate) frame: usize,
    /// Producer-owned fold growth and scratch, independent of worker
    /// retirement.
    pub(crate) replacement: usize,
    /// Optional bounded checkpoint candidate capacity.
    pub(crate) checkpoint: usize,
    /// Caller-owned auxiliary projection vectors retained by the replacement.
    pub(crate) projections: usize,
}

impl RetentionCharge {
    /// Computes the checked aggregate reservation.
    fn total(self) -> Option<usize> {
        [
            self.frame,
            self.replacement,
            self.checkpoint,
            self.projections,
        ]
        .into_iter()
        .try_fold(0usize, usize::checked_add)
    }
}

/// Fully encoded frame built only after count and byte reservations succeed.
pub(crate) struct StagedFrame {
    /// Encoded CBOR payload.
    pub(crate) payload: Vec<u8>,
    /// Optional complete checkpoint replacement.
    pub(crate) checkpoint: Option<super::worker::AgentCheckpointCandidate>,
    /// Typed semantic role of this frame.
    pub(crate) kind: StagedFrameKind,
}

/// Count permit acquired before any serialized-size counting pass.
pub(crate) struct FrameReservation {
    /// Exact owner state and ledger holding this reservation.
    shared: Arc<Shared>,
    /// Allocation-free shared exact capability identity.
    identity: Arc<LeaseIdentity>,
    /// Rejection generation when this provisional frame acquired capacity.
    capacity_rejections_at_reservation: u64,
    /// Whether this permit transferred into a byte reservation.
    transferred: bool,
    /// Capacity incremental output may not consume; ordinary terminals and
    /// control facts keep the full shared ceiling.
    output_headroom_bytes: usize,
}

impl FrameReservation {
    /// Reserves aggregate retained bytes before encoding, cloning, or folding.
    pub(crate) fn reserve_bytes(
        mut self,
        charge: RetentionCharge,
    ) -> Result<StagingReservation, PersistenceAdmissionError> {
        let caller_bytes = charge.total().ok_or(PersistenceAdmissionError::Full)?;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        validate_generation(
            &state,
            self.shared.owner_epoch,
            self.identity.owner_epoch,
            &self.identity.stream,
            self.identity.generation,
        )?;
        let registered = state
            .streams
            .get(&self.identity.stream)
            .expect("validated stream exists");
        let internal_bytes = internal_job_charge(registered);
        let bytes = caller_bytes
            .checked_add(internal_bytes)
            .ok_or(PersistenceAdmissionError::Full)?;
        if bytes > available_bytes(&self.shared, &state).saturating_sub(self.output_headroom_bytes)
        {
            state.ledger.frames = state
                .ledger
                .frames
                .checked_sub(1)
                .expect("byte rejection releases its frame reservation");
            self.transferred = true;
            report_capacity_full(&self.shared, &mut state, PersistenceCapacityLimit::Bytes);
            return Err(PersistenceAdmissionError::Full);
        }
        state.ledger.bytes += bytes;
        self.transferred = true;
        drop(state);
        Ok(StagingReservation {
            shared: Arc::clone(&self.shared),
            identity: Arc::clone(&self.identity),
            charge,
            bytes,
            internal_bytes,
            capacity_rejections_at_reservation: self.capacity_rejections_at_reservation,
            settled: false,
            output_headroom_bytes: self.output_headroom_bytes,
        })
    }
}

impl Drop for FrameReservation {
    fn drop(&mut self) {
        if self.transferred {
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ledger.frames = state
            .ledger
            .frames
            .checked_sub(1)
            .expect("frame reservation released exactly once");
        report_capacity_recovered(&self.shared, &mut state);
        self.shared.wake.notify_all();
    }
}

/// Aggregate byte permit held while fallible staging occurs off-side.
pub(crate) struct StagingReservation {
    /// Exact owner state and ledger holding this reservation.
    shared: Arc<Shared>,
    /// Allocation-free shared exact capability identity.
    identity: Arc<LeaseIdentity>,
    /// Typed charge checked against actual prebuilt capacities at commit.
    charge: RetentionCharge,
    /// Exact aggregate bytes reserved.
    bytes: usize,
    /// Foundation-owned fixed/key/handle/debt charge.
    internal_bytes: usize,
    /// Detects other admissions rejected while this attempt held capacity.
    capacity_rejections_at_reservation: u64,
    /// Whether permits transferred into the FIFO or were already rolled back.
    settled: bool,
    /// Same lower ceiling used during initial scratch admission.
    output_headroom_bytes: usize,
}

impl StagingReservation {
    /// Adds the measured frame and fold charge after a separately reserved
    /// validation/sizing pass. Failure releases the original reservation too.
    pub(crate) fn extend_to(
        mut self,
        charge: RetentionCharge,
    ) -> Result<Self, PersistenceAdmissionError> {
        let bytes = charge
            .total()
            .and_then(|bytes| bytes.checked_add(self.internal_bytes))
            .ok_or(PersistenceAdmissionError::Full)?;
        let additional = bytes
            .checked_sub(self.bytes)
            .expect("extended charge retains validation scratch");
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        validate_generation(
            &state,
            self.shared.owner_epoch,
            self.identity.owner_epoch,
            &self.identity.stream,
            self.identity.generation,
        )?;
        if additional
            > available_bytes(&self.shared, &state).saturating_sub(self.output_headroom_bytes)
        {
            // Roll back this attempt under the same lock as the Full edge.
            // Its own scratch release must not wake an identical retry. But
            // another producer rejected while we held capacity may now fit,
            // even if its Full report coalesced with an older pressure edge.
            self.release_staging(&mut state);
            self.settled = true;
            if state.capacity_rejections != self.capacity_rejections_at_reservation {
                report_capacity_recovered(&self.shared, &mut state);
            }
            report_capacity_full(&self.shared, &mut state, PersistenceCapacityLimit::Bytes);
            self.shared.wake.notify_all();
            return Err(PersistenceAdmissionError::Full);
        }
        state.ledger.bytes += additional;
        self.bytes = bytes;
        self.charge = charge;
        drop(state);
        Ok(self)
    }

    /// Irrevocably admits one frame, then finishes its exclusive synchronous
    /// fold.
    ///
    /// The mutex protects only lease checks and preallocated FIFO insertion.
    /// The worker may write before `fold` finishes, but callers cannot observe
    /// success or publish until it returns. A fold panic aborts the process:
    /// an embedding caller must never catch an unwind and reuse partial state.
    pub(crate) fn commit_fold<T>(
        mut self,
        frame: StagedFrame,
        fold: impl FnOnce() -> T,
    ) -> Result<T, PersistenceAdmissionError> {
        frame.validate_charge(self.charge)?;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        validate_generation(
            &state,
            self.shared.owner_epoch,
            self.identity.owner_epoch,
            &self.identity.stream,
            self.identity.generation,
        )?;
        let lifecycle = state
            .streams
            .get(&self.identity.stream)
            .expect("validated stream remains registered")
            .lifecycle;
        match (lifecycle, &frame.kind) {
            (StreamLifecycle::ReservedNewAgent, StagedFrameKind::FirstAgent(_)) => {
                state
                    .streams
                    .get_mut(&self.identity.stream)
                    .expect("validated stream remains registered")
                    .lifecycle = StreamLifecycle::CreationQueued;
            }
            (StreamLifecycle::CreationQueued, StagedFrameKind::Ordinary)
            | (StreamLifecycle::Prepared, StagedFrameKind::Ordinary) => {}
            (StreamLifecycle::ReservedNewAgent, StagedFrameKind::Ordinary) => {
                return Err(PersistenceAdmissionError::NotPrepared);
            }
            (
                StreamLifecycle::CreationQueued | StreamLifecycle::Prepared,
                StagedFrameKind::FirstAgent(_),
            ) => return Err(PersistenceAdmissionError::StaleLease),
            (lifecycle, _) => return Err(lifecycle_admission_error(lifecycle)),
        }
        let admission_watermark = state.next_frame_token;
        state.next_frame_token = admission_watermark.checked_successor();
        state.last_admitted_frame = Some(admission_watermark);
        let mut job = FrameJob::from_reservation(
            Arc::clone(&self.identity),
            frame,
            self.charge,
            self.bytes,
            self.internal_bytes,
            admission_watermark,
        );
        // This is the irreversible single-frame cut. Producer staging remains
        // charged even if the worker retires the frame before the fold returns.
        state
            .streams
            .get_mut(&self.identity.stream)
            .expect("validated stream remains registered")
            .active_folds += 1;
        job.release_staging_replacement();
        state.frames.push_back(job);
        self.settled = true;
        drop(state);
        self.shared.wake.notify_one();
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(fold)) {
            Ok(result) => result,
            Err(_) => std::process::abort(),
        };
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .streams
            .get_mut(&self.identity.stream)
            .expect("active fold prevents stream retirement")
            .active_folds -= 1;
        state.ledger.bytes = state
            .ledger
            .bytes
            .checked_sub(self.charge.replacement)
            .expect("completed producer fold releases its independent staging");
        report_capacity_recovered(&self.shared, &mut state);
        self.shared.wake.notify_all();
        Ok(result)
    }

    /// Test adapter exercising the same admission cut with a simple
    /// replacement.
    #[cfg(test)]
    pub(crate) fn commit_swap<T>(
        self,
        target: &mut T,
        mut replacement: T,
        frame: StagedFrame,
    ) -> Result<(), PersistenceAdmissionError> {
        self.commit_fold(frame, || {
            mem::swap(target, &mut replacement);
            drop(replacement);
        })
    }

    /// Returns this provisional frame and its bytes without claiming recovery.
    fn release_staging(&self, state: &mut AdmissionState) {
        state.ledger.frames = state
            .ledger
            .frames
            .checked_sub(1)
            .expect("staging frame released exactly once");
        state.ledger.bytes = state
            .ledger
            .bytes
            .checked_sub(self.bytes)
            .expect("staging bytes released exactly once");
    }
}

impl Drop for StagingReservation {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        self.release_staging(&mut state);
        report_capacity_recovered(&self.shared, &mut state);
        self.shared.wake.notify_all();
    }
}

/// One Harness-lifecycle owner of all durable semantic streams.
pub struct SemanticPersistenceOwner {
    /// Shared registry, ledger, FIFO, and wakeup.
    shared: Arc<Shared>,
    /// Worker handle retained only to keep one explicit lifecycle owner.
    worker: Option<thread::JoinHandle<()>>,
}

impl fmt::Debug for SemanticPersistenceOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SemanticPersistenceOwner")
            .field("owner_epoch", &self.shared.owner_epoch)
            .finish_non_exhaustive()
    }
}

pub(crate) struct Shared {
    /// Immutable for this harness lifecycle; offline readers have no receiving
    /// harness.
    pub(super) agent_load: super::agent_load::AgentLoadAdmission,
    /// Unique process-local owner epoch.
    pub(crate) owner_epoch: u64,
    /// Hard aggregate capacity.
    pub(crate) capacity: PersistenceCapacity,
    /// Injectable production filesystem boundary.
    pub(crate) backend: Arc<dyn PersistenceBackend>,
    /// Registry, exact ledger, and committed FIFO.
    pub(crate) state: Mutex<AdmissionState>,
    /// Notification paired with state and retry deadlines.
    pub(crate) wake: Condvar,
    /// Content-free harness-loop wake installed by the lifecycle owner.
    operational_wake: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Coalesces arbitrarily many bounded outcomes into one outstanding wake.
    operational_wake_pending: AtomicBool,
    /// Deterministic pause immediately before due derived work is selected.
    #[cfg(test)]
    pub(crate) derived_work_pause: DerivedWorkPause,
    /// Deterministic pause between rollback poison and debt retirement.
    #[cfg(test)]
    pub(crate) rollback_poison_pause: RollbackPoisonPause,
    /// Deterministic preparation and release lifecycle cuts.
    #[cfg(test)]
    pub(crate) preparation_pause: PreparationPause,
}

/// Test-only worker pause at the command-versus-derived-work scheduling cut.
#[cfg(test)]
pub(crate) struct DerivedWorkPause {
    /// Armed, reached, and released state for one pause.
    pub(crate) state: Mutex<DerivedWorkPauseState>,
    /// Waiters observing or releasing the pause.
    pub(crate) wake: Condvar,
}

/// Named state for one deterministic derived-work scheduling pause.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct DerivedWorkPauseState {
    /// Whether the next due derived-work cut should pause.
    pub(crate) armed: bool,
    /// Whether the worker has reached the armed cut.
    pub(crate) reached: bool,
    /// Whether the test has released the paused worker.
    pub(crate) released: bool,
}

/// Test-only worker pause after rollback poison and before FIFO continuation.
#[cfg(test)]
pub(crate) struct RollbackPoisonPause {
    /// Armed, reached, and released state for one pause.
    pub(crate) state: Mutex<RollbackPoisonPauseState>,
    /// Waiters observing or releasing the pause.
    pub(crate) wake: Condvar,
}

/// Named state for one deterministic post-poison worker pause.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RollbackPoisonPauseState {
    /// Whether the next rollback poison should pause.
    pub(crate) armed: bool,
    /// Whether the worker has retained the lock and reached the pause.
    pub(crate) reached: bool,
    /// Whether the test has released the paused worker.
    pub(crate) released: bool,
}

/// Test-only pause between a provisional preparation registration and enqueue.
#[cfg(test)]
pub(crate) struct PreparationPause {
    /// Armed cut and its reached/released state.
    pub(crate) state: Mutex<PreparationPauseState>,
    /// Waiters observing or releasing the pause.
    pub(crate) wake: Condvar,
}

/// Named prepare/release lifecycle cuts used by deterministic race tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PreparationPauseCut {
    /// An existing agent has registered its provisional generation.
    AgentRegistered,
    /// A session has registered its ordinary stream but not its restore stream.
    SessionPartiallyRegistered,
    /// A session has registered both provisional generations.
    SessionRegistered,
    /// Every selected release handle is dropped, before Released publication.
    ReleaseHandlesDropped,
}

/// State for one deterministic lifecycle pause.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct PreparationPauseState {
    /// The next lifecycle cut to pause at.
    pub(crate) armed: Option<PreparationPauseCut>,
    /// Whether the armed cut has been reached.
    pub(crate) reached: bool,
    /// Whether the test has released the paused caller.
    pub(crate) released: bool,
}

pub(crate) struct AdmissionState {
    /// Opt-in housekeeping wake; observers without eviction consumers must not
    /// change runtime scheduling merely by preparing readable prefixes.
    pub(crate) agent_history_wakes_enabled: bool,
    /// Coalesced housekeeping edge; never a publication/durability barrier.
    pub(crate) agent_history_readable: bool,
    /// False after shutdown begins or every worker exit.
    pub(crate) available: bool,
    /// Whether owner-initiated shutdown explains the worker exit.
    pub(crate) shutting_down: bool,
    /// Set after the sole worker dropped every mutable filesystem handle.
    pub(crate) worker_exited: bool,
    /// One-shot deterministic test rejection before count admission.
    pub(crate) rejected_admissions_remaining: usize,
    /// Successful admissions to allow before the injected rejection run.
    pub(crate) admissions_before_rejection: usize,
    /// Test-only byte ceiling for exercising real two-stage admission cheaply.
    #[cfg(any(test, feature = "test-persistence"))]
    pub(crate) byte_capacity_for_test: Option<usize>,
    /// Holds accepted FIFO frames before worker append, without holding the
    /// mutex.
    #[cfg(any(test, feature = "test-persistence"))]
    pub(crate) frame_writes_paused_for_test: bool,
    /// Next generation allocated within this owner.
    pub(crate) next_generation: u64,
    /// Next owner-local authoritative FIFO acceptance token.
    pub(crate) next_frame_token: FrameAdmissionToken,
    /// Most recently allocated authoritative FIFO acceptance token.
    pub(crate) last_admitted_frame: Option<FrameAdmissionToken>,
    /// Most recent FIFO disposition, sufficient because touch captures latest
    /// admission.
    pub(crate) last_frame_disposition: Option<(FrameAdmissionToken, bool)>,
    /// Exact state of every registered stream.
    pub(crate) streams: HashMap<StreamIdentity, RegisteredStream>,
    /// Preallocated authoritative FIFO.
    pub(crate) frames: VecDeque<FrameJob>,
    /// Preallocated typed lifecycle command queue.
    pub(crate) commands: VecDeque<WorkerCommand>,
    /// Exact aggregate retained-resource ledger.
    pub(crate) ledger: ResourceLedger,
    /// Bounded content-free worker outcomes for diagnostics and deterministic
    /// tests.
    pub(crate) failures: VecDeque<PersistenceFailure>,
    /// Matching lifecycle at the exact rollback-failure insertion cut.
    #[cfg(test)]
    rollback_failure_lifecycle_at_publication: Option<StreamLifecycle>,
    /// Active edge-triggered capacity pressure.
    capacity_pressure: Option<PersistenceCapacityPressure>,
    /// Counts every Full report, including reports coalesced into an older
    /// edge.
    capacity_rejections: u64,
    /// Newly entered pressure edge awaiting observation.
    capacity_full_pending: Option<PersistenceCapacityPressure>,
    /// Most recent recovery edge awaiting observation.
    capacity_recovered: Option<PersistenceUsage>,
    /// Whether a recovery cycle still owns an eventual drained edge.
    recovery_in_progress: bool,
    /// Most recent fully drained recovery edge awaiting observation.
    capacity_drained: Option<PersistenceUsage>,
}

#[derive(Default)]
pub(crate) struct ResourceLedger {
    /// Staged, queued, and in-flight authoritative frames.
    pub(crate) frames: usize,
    /// Aggregate staging, queue, registry, handle, and debt bytes.
    pub(crate) bytes: usize,
    /// Registered stream/handle permits.
    pub(crate) streams: usize,
}

pub(crate) struct RegisteredStream {
    /// Reserved for store handoff or adoption by final shutdown after live
    /// retirement.
    pub(super) individual_retirement: bool,
    /// Admitted producer folds whose staging and exclusive projection are live.
    pub(super) active_folds: usize,
    /// Weak physical Agent lock and scoped off-loop custody count.
    pub(super) agent_io: super::agent_io_guard::AgentIoState,
    /// Worker-proven complete-written prefix, absent before its first capture.
    pub(super) readable_agent: Option<super::agent_history_prefix::ReadableAgentJournal>,
    /// Current generation for stale-writer rejection.
    pub(crate) generation: PersistenceGeneration,
    /// Explicit lifecycle state.
    pub(crate) lifecycle: StreamLifecycle,
    /// Journal path retained and charged for this generation.
    pub(crate) journal_path: PathBuf,
    /// Exact child-before-parent directory durability targets.
    pub(crate) pending_directory_targets: Arc<[PathBuf]>,
    /// Exact bytes released after one-shot inherited/creation debt succeeds.
    pub(crate) directory_charge: usize,
    /// Exact registry/path/handle accounting retained until release.
    pub(crate) registry_charge: usize,
}

impl SemanticPersistenceOwner {
    /// Bind the receiving harness's immutable saved-agent policy before startup
    /// admission.
    pub fn bind_agent_load_policy(
        &self,
        admit: impl Fn(&std::path::Path) -> bool + Send + Sync + 'static,
    ) {
        self.shared.agent_load.bind(admit);
    }

    /// Whether bounded inspection must use attributed facts rather than
    /// unscoped checkpoints.
    pub(crate) fn agent_load_policy_bound(&self) -> bool {
        self.shared.agent_load.is_bound()
    }

    /// Apply the same policy to read-only histories outside writer preparation.
    pub fn authorize_agent_records(
        &self,
        agent: &tau_proto::AgentId,
        records: &[crate::PersistedAgentEvent],
    ) -> std::io::Result<()> {
        self.shared.agent_load.check_records(agent, records)
    }

    /// Returns the process-unique identity of this lifecycle owner.
    #[must_use]
    pub fn owner_epoch(&self) -> u64 {
        self.shared.owner_epoch
    }

    /// Starts the unique persistence worker with fixed aggregate capacity.
    pub fn new(capacity: PersistenceCapacity) -> Result<Self, PersistenceAdmissionError> {
        Self::with_backend(capacity, Arc::new(FilesystemBackend))
    }

    /// Starts one owner against an injected production-operation backend.
    #[cfg(test)]
    pub(crate) fn with_test_backend(
        capacity: PersistenceCapacity,
        backend: Arc<dyn PersistenceBackend>,
    ) -> Result<Self, PersistenceAdmissionError> {
        Self::with_backend(capacity, backend)
    }

    fn with_backend(
        capacity: PersistenceCapacity,
        backend: Arc<dyn PersistenceBackend>,
    ) -> Result<Self, PersistenceAdmissionError> {
        let baseline_bytes = capacity
            .max_frames
            .checked_mul(mem::size_of::<FrameJob>() + mem::size_of::<PersistenceFailure>())
            .and_then(|bytes| {
                capacity
                    .max_streams
                    .checked_mul(
                        mem::size_of::<StreamIdentity>()
                            + mem::size_of::<RegisteredStream>()
                            + mem::size_of::<WorkerCommand>()
                            + super::worker::touch_debt_charge()
                            + mem::size_of::<(FrameAdmissionToken, bool)>(),
                    )
                    .and_then(|registry| bytes.checked_add(registry))
            })
            .ok_or(PersistenceAdmissionError::Full)?;
        if baseline_bytes > capacity.max_bytes {
            return Err(PersistenceAdmissionError::Full);
        }
        let mut owner_epoch = NEXT_OWNER_EPOCH.load(Ordering::Relaxed);
        loop {
            let next = owner_epoch.checked_add(1).ok_or_else(|| {
                PersistenceAdmissionError::Lifecycle("owner epoch exhausted".to_owned())
            })?;
            match NEXT_OWNER_EPOCH.compare_exchange_weak(
                owner_epoch,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => owner_epoch = current,
            }
        }
        let shared = Arc::new(Shared {
            agent_load: Default::default(),
            owner_epoch,
            capacity,
            backend,
            state: Mutex::new(AdmissionState {
                agent_history_wakes_enabled: false,
                agent_history_readable: false,
                available: true,
                shutting_down: false,
                worker_exited: false,
                rejected_admissions_remaining: 0,
                admissions_before_rejection: 0,
                #[cfg(any(test, feature = "test-persistence"))]
                byte_capacity_for_test: None,
                #[cfg(any(test, feature = "test-persistence"))]
                frame_writes_paused_for_test: false,
                next_generation: 1,
                next_frame_token: FrameAdmissionToken::FIRST,
                last_admitted_frame: None,
                last_frame_disposition: None,
                streams: HashMap::with_capacity(capacity.max_streams),
                frames: VecDeque::with_capacity(capacity.max_frames),
                commands: VecDeque::with_capacity(capacity.max_streams),
                ledger: ResourceLedger {
                    bytes: baseline_bytes,
                    ..ResourceLedger::default()
                },
                failures: VecDeque::with_capacity(capacity.max_frames),
                #[cfg(test)]
                rollback_failure_lifecycle_at_publication: None,
                capacity_pressure: None,
                capacity_rejections: 0,
                capacity_full_pending: None,
                capacity_recovered: None,
                recovery_in_progress: false,
                capacity_drained: None,
            }),
            wake: Condvar::new(),
            operational_wake: Mutex::new(None),
            operational_wake_pending: AtomicBool::new(false),
            #[cfg(test)]
            derived_work_pause: DerivedWorkPause {
                state: Mutex::new(DerivedWorkPauseState::default()),
                wake: Condvar::new(),
            },
            #[cfg(test)]
            rollback_poison_pause: RollbackPoisonPause {
                state: Mutex::new(RollbackPoisonPauseState::default()),
                wake: Condvar::new(),
            },
            #[cfg(test)]
            preparation_pause: PreparationPause {
                state: Mutex::new(PreparationPauseState::default()),
                wake: Condvar::new(),
            },
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("tau-semantic-persistence".to_owned())
            .spawn(move || worker_main(worker_shared))
            .map_err(|error| PersistenceAdmissionError::Lifecycle(error.to_string()))?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Drains bounded content-free asynchronous failure outcomes.
    pub fn drain_failures(&self) -> Vec<PersistenceFailure> {
        self.shared
            .operational_wake_pending
            .store(false, Ordering::Release);
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.failures.drain(..).collect()
    }

    /// Installs the process-local wake used for failure observation and
    /// retained publication retry.
    ///
    /// The callback must return immediately and must not call back into this
    /// owner; it can run while an admission transition owns the state lock.
    pub fn set_operational_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        *self
            .shared
            .operational_wake
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::clone(&wake));
        let pending = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            !state.failures.is_empty()
                || (state.agent_history_wakes_enabled && state.agent_history_readable)
                || state.capacity_full_pending.is_some()
                || state.capacity_recovered.is_some()
                || state.capacity_drained.is_some()
        };
        if pending {
            self.shared
                .operational_wake_pending
                .store(true, Ordering::Release);
            wake();
        }
    }

    /// Drains bounded failures and edge-triggered capacity transitions without
    /// exposing stream identities or persisted content.
    pub fn drain_operational_status(&self) -> PersistenceOperationalStatus {
        self.shared
            .operational_wake_pending
            .store(false, Ordering::Release);
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        PersistenceOperationalStatus {
            agent_history_readable: mem::take(&mut state.agent_history_readable),
            usage: usage(&state.ledger),
            failures: state.failures.drain(..).collect(),
            capacity_full: state.capacity_full_pending.take(),
            recovered: state.capacity_recovered.take(),
            drained: state.capacity_drained.take(),
        }
    }

    /// Enables coalesced complete-written history housekeeping notifications.
    /// Stores opt in only when an eviction consumer is ready; this never gates
    /// publication or waits for filesystem work.
    pub fn enable_agent_history_wakes(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.agent_history_wakes_enabled = true;
        if state.agent_history_readable {
            notify_operational(&self.shared);
        }
    }

    /// Waits on the owner condition variable for one exact deterministic test
    /// outcome.
    #[cfg(test)]
    pub(crate) fn wait_for_failure_for_test(
        &self,
        kind: PersistenceFailureKind,
        timeout: Duration,
    ) -> bool {
        self.wait_for_matching_failure_for_test(timeout, |failure| failure.kind == kind)
    }

    /// Parks a deterministic test waiter before allowing the worker to publish
    /// one exact failure.
    #[cfg(test)]
    pub(crate) fn wait_for_failure_after_ready_for_test(
        &self,
        kind: PersistenceFailureKind,
        timeout: Duration,
        ready: mpsc::SyncSender<()>,
    ) -> bool {
        self.shared
            .operational_wake_pending
            .store(false, Ordering::Release);
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        ready
            .send(())
            .expect("failure waiter readiness receiver remains");
        let (mut state, _) = self
            .shared
            .wake
            .wait_timeout_while(state, timeout, |state| {
                !state.failures.iter().any(|failure| failure.kind == kind)
            })
            .unwrap_or_else(|e| e.into_inner());
        if let Some(index) = state
            .failures
            .iter()
            .position(|failure| failure.kind == kind)
        {
            state.failures.remove(index);
            true
        } else {
            false
        }
    }

    /// Arms one deterministic worker pause before it selects due derived work.
    #[cfg(test)]
    pub(crate) fn arm_derived_work_pause_for_test(&self) {
        let mut state = self
            .shared
            .derived_work_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *state = DerivedWorkPauseState {
            armed: true,
            ..DerivedWorkPauseState::default()
        };
    }

    /// Waits until the worker reaches the armed derived-work scheduling cut.
    #[cfg(test)]
    pub(crate) fn wait_for_derived_work_pause_for_test(&self, timeout: Duration) -> bool {
        let state = self
            .shared
            .derived_work_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (state, _) = self
            .shared
            .derived_work_pause
            .wake
            .wait_timeout_while(state, timeout, |state| !state.reached)
            .unwrap_or_else(|error| error.into_inner());
        state.reached
    }

    /// Releases the worker from the armed derived-work scheduling cut.
    #[cfg(test)]
    pub(crate) fn release_derived_work_pause_for_test(&self) {
        let mut state = self
            .shared
            .derived_work_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.released = true;
        self.shared.derived_work_pause.wake.notify_all();
    }

    /// Arms one deterministic worker pause after rollback poison.
    #[cfg(test)]
    pub(crate) fn arm_rollback_poison_pause_for_test(&self) {
        let mut state = self
            .shared
            .rollback_poison_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *state = RollbackPoisonPauseState {
            armed: true,
            ..RollbackPoisonPauseState::default()
        };
    }

    /// Waits until the worker has published rollback poison and paused.
    #[cfg(test)]
    pub(crate) fn wait_for_rollback_poison_pause_for_test(&self, timeout: Duration) -> bool {
        let state = self
            .shared
            .rollback_poison_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (state, _) = self
            .shared
            .rollback_poison_pause
            .wake
            .wait_timeout_while(state, timeout, |state| !state.reached)
            .unwrap_or_else(|error| error.into_inner());
        state.reached
    }

    /// Releases the worker from the post-rollback-poison pause.
    #[cfg(test)]
    pub(crate) fn release_rollback_poison_pause_for_test(&self) {
        let mut state = self
            .shared
            .rollback_poison_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.released = true;
        self.shared.rollback_poison_pause.wake.notify_all();
    }

    /// Arms one deterministic preparation or release lifecycle pause.
    #[cfg(test)]
    pub(crate) fn arm_preparation_pause_for_test(&self, cut: PreparationPauseCut) {
        let mut state = self
            .shared
            .preparation_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert!(state.armed.is_none(), "preparation pause already armed");
        *state = PreparationPauseState {
            armed: Some(cut),
            reached: false,
            released: false,
        };
    }

    /// Waits until a lifecycle caller reaches the armed cut.
    #[cfg(test)]
    pub(crate) fn wait_for_preparation_pause_for_test(&self, timeout: Duration) -> bool {
        let state = self
            .shared
            .preparation_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (state, _) = self
            .shared
            .preparation_pause
            .wake
            .wait_timeout_while(state, timeout, |state| !state.reached)
            .unwrap_or_else(|error| error.into_inner());
        state.reached
    }

    /// Releases a lifecycle caller from the armed cut.
    #[cfg(test)]
    pub(crate) fn release_preparation_pause_for_test(&self) {
        let mut state = self
            .shared
            .preparation_pause
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.released = true;
        self.shared.preparation_pause.wake.notify_all();
    }

    /// Waits until at least `count` preparation commands are queued.
    #[cfg(test)]
    pub(crate) fn wait_for_preparation_commands_for_test(
        &self,
        count: usize,
        timeout: Duration,
    ) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = self
            .shared
            .wake
            .wait_timeout_while(state, timeout, |state| {
                preparation_command_count(&state.commands) < count
            })
            .unwrap_or_else(|error| error.into_inner());
        preparation_command_count(&state.commands) >= count
    }

    /// Waits until the sole persistence worker has completed its exit guard.
    #[cfg(test)]
    pub(crate) fn wait_for_worker_exit_for_test(&self, timeout: Duration) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = self
            .shared
            .wake
            .wait_timeout_while(state, timeout, |state| !state.worker_exited)
            .unwrap_or_else(|error| error.into_inner());
        state.worker_exited
    }

    /// Waits until one release command is durably present in the worker queue.
    #[cfg(test)]
    pub(crate) fn wait_for_release_command_for_test(&self, timeout: Duration) -> bool {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (state, _) = self
            .shared
            .wake
            .wait_timeout_while(state, timeout, |state| {
                !state
                    .commands
                    .iter()
                    .any(|command| matches!(command, WorkerCommand::Release { .. }))
            })
            .unwrap_or_else(|error| error.into_inner());
        state
            .commands
            .iter()
            .any(|command| matches!(command, WorkerCommand::Release { .. }))
    }

    /// Waits for one exact stream-local deterministic test failure without
    /// consuming failures from other streams.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn wait_for_stream_failure_for_test(
        &self,
        stream: &StreamIdentity,
        kind: PersistenceFailureKind,
    ) {
        self.shared
            .operational_wake_pending
            .store(false, Ordering::Release);
        let matches =
            |failure: &PersistenceFailure| failure.kind == kind && failure.stream() == Some(stream);
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self
            .shared
            .wake
            .wait_while(state, |state| !state.failures.iter().any(&matches))
            .unwrap_or_else(|e| e.into_inner());
        let index = state
            .failures
            .iter()
            .position(matches)
            .expect("condition wait returned with a matching persistence failure");
        state.failures.remove(index);
    }

    /// Waits for and removes the first deterministic failure matching one test
    /// predicate.
    #[cfg(test)]
    fn wait_for_matching_failure_for_test(
        &self,
        timeout: Duration,
        matches: impl Fn(&PersistenceFailure) -> bool,
    ) -> bool {
        self.shared
            .operational_wake_pending
            .store(false, Ordering::Release);
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (mut state, _) = self
            .shared
            .wake
            .wait_timeout_while(state, timeout, |state| !state.failures.iter().any(&matches))
            .unwrap_or_else(|e| e.into_inner());
        if let Some(index) = state.failures.iter().position(matches) {
            state.failures.remove(index);
            true
        } else {
            false
        }
    }

    /// Returns exact retained ledger totals for deterministic capacity tests.
    #[cfg(test)]
    pub(crate) fn ledger_for_test(&self) -> (usize, usize, usize) {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            state.ledger.frames,
            state.ledger.bytes,
            state.ledger.streams,
        )
    }

    /// Returns the matching lifecycle captured at rollback-failure insertion.
    #[cfg(test)]
    pub(crate) fn rollback_failure_lifecycle_at_publication_for_test(
        &self,
    ) -> Option<StreamLifecycle> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rollback_failure_lifecycle_at_publication
    }

    /// Makes every generation unavailable after an unrecoverable lifecycle cut.
    pub fn fail_stop(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.available = false;
        drop(state);
        self.shared.wake.notify_all();
    }

    /// Injects one deterministic pre-publication admission rejection.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn reject_next_admission_for_test(&self) {
        self.reject_admissions_for_test(1);
    }

    /// Pauses or releases accepted worker frames before their first write.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn pause_frame_writes_for_test(&self, paused: bool) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.frame_writes_paused_for_test = paused;
        drop(state);
        self.shared.wake.notify_all();
    }

    /// Sets a stable test byte ceiling above current usage. Worker retirement,
    /// not resetting this ceiling, must provide the subsequent capacity wake.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn limit_available_bytes_for_test(&self, remaining: usize) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let limit = state
            .ledger
            .bytes
            .checked_add(remaining)
            .expect("test limit");
        assert!(limit <= self.shared.capacity.max_bytes);
        state.byte_capacity_for_test = Some(limit);
    }

    /// Injects a bounded run of deterministic admission rejections.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn reject_admissions_for_test(&self, count: usize) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.admissions_before_rejection = 0;
        state.rejected_admissions_remaining = count;
    }

    /// Injects rejections after a fixed number of successful admissions.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn reject_admissions_after_for_test(&self, successful: usize, count: usize) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.admissions_before_rejection = successful;
        state.rejected_admissions_remaining = count;
    }

    /// Emits the same capacity-ready edge as worker disposal for deterministic
    /// harness tests.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn signal_capacity_ready_for_test(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.rejected_admissions_remaining = 0;
        state.admissions_before_rejection = 0;
        report_capacity_recovered(&self.shared, &mut state);
    }

    /// Require durable fixture writes before a test opens a separate reader.
    /// Parallel fixture setup can queue many real filesystem syncs at once.
    #[cfg(any(test, feature = "test-persistence"))]
    pub(crate) fn wait_for_fixture_durability(&self) -> Result<(), PersistenceAdmissionError> {
        let timeout = Duration::from_secs(15);
        match self.wait_for_latest_durability_for_test(timeout) {
            DurabilityBarrierOutcome::Durable => Ok(()),
            DurabilityBarrierOutcome::DeadlineExpired => Err(PersistenceAdmissionError::Lifecycle(
                format!("fixture durability deadline expired after {timeout:?}"),
            )),
            DurabilityBarrierOutcome::UnavailableOrFailed => {
                Err(PersistenceAdmissionError::Lifecycle(
                    "fixture durability barrier unavailable or failed".to_owned(),
                ))
            }
        }
    }

    /// Waits within `timeout` for every currently accepted frame to become
    /// durable.
    ///
    /// Returns [`DurabilityBarrierOutcome::Durable`] after all debt drains,
    /// [`DurabilityBarrierOutcome::DeadlineExpired`] when the bound expires, or
    /// [`DurabilityBarrierOutcome::UnavailableOrFailed`] when the owner or
    /// worker cannot complete the barrier.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn wait_for_latest_durability_for_test(
        &self,
        timeout: Duration,
    ) -> DurabilityBarrierOutcome {
        let (reply, receive) = mpsc::sync_channel(1);
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.available {
                return DurabilityBarrierOutcome::UnavailableOrFailed;
            }
            state
                .commands
                .push_back(WorkerCommand::DurabilityBarrier { reply });
        }
        self.shared.wake.notify_one();
        match receive.recv_timeout(timeout) {
            Ok(Ok(())) => DurabilityBarrierOutcome::Durable,
            Err(mpsc::RecvTimeoutError::Timeout) => DurabilityBarrierOutcome::DeadlineExpired,
            Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                DurabilityBarrierOutcome::UnavailableOrFailed
            }
        }
    }

    /// Prepares one canonical store root on the sole mutable filesystem worker.
    pub(crate) fn prepare_root(&self, path: PathBuf) -> Result<(), PersistenceAdmissionError> {
        let (reply, receive) = mpsc::sync_channel(1);
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.available {
                return Err(PersistenceAdmissionError::Unavailable);
            }
            state
                .commands
                .push_back(WorkerCommand::PrepareRoot { path, reply });
        }
        self.shared.wake.notify_one();
        receive
            .recv()
            .unwrap_or(Err(PersistenceAdmissionError::Unavailable))
    }

    /// Reserves a new durable agent without touching its canonical path.
    ///
    /// Only its matching first `AgentStarted` frame can consume the returned
    /// lease.
    pub(crate) fn reserve_new_agent(
        &self,
        agent_id: tau_proto::AgentId,
        journal_path: PathBuf,
    ) -> Result<PersistenceLease, PersistenceAdmissionError> {
        self.register(
            StreamIdentity::Agent(agent_id),
            journal_path,
            StreamLifecycle::ReservedNewAgent,
        )
    }

    /// Prepares and strictly recovers one existing agent on the sole worker.
    pub(crate) fn prepare_existing_agent(
        &self,
        agent_id: tau_proto::AgentId,
        journal_path: PathBuf,
        expected_creation: Option<super::HistoricalCreation>,
    ) -> Result<PreparedAgentStream, PersistenceAdmissionError> {
        let lease = self.register(
            StreamIdentity::Agent(agent_id),
            journal_path,
            StreamLifecycle::Preparing,
        )?;
        #[cfg(test)]
        pause_preparation_for_test(&self.shared, PreparationPauseCut::AgentRegistered);
        let (reply, receive) = mpsc::sync_channel(1);
        let queued = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.available {
                let exclusive_cut = expected_creation.map(|_| state.next_frame_token);
                state.commands.push_back(WorkerCommand::PrepareAgent {
                    identity: Arc::clone(&lease.identity),
                    expected_creation,
                    exclusive_cut,
                    reply,
                });
                true
            } else {
                false
            }
        };
        if !queued {
            self.unregister(&lease);
            return Err(PersistenceAdmissionError::Unavailable);
        }
        self.shared.wake.notify_one();
        match receive.recv() {
            Ok(Ok(PreparationResult::Agent(events))) => Ok(PreparedAgentStream { lease, events }),
            Ok(Ok(PreparationResult::Session { .. })) => {
                unreachable!("agent preparation returns agent records")
            }
            Ok(Err(error)) => {
                self.unregister(&lease);
                Err(error)
            }
            Err(_) => {
                self.unregister(&lease);
                Err(PersistenceAdmissionError::Unavailable)
            }
        }
    }

    /// Prepares both canonical session streams and manifest on the sole worker.
    pub(crate) fn prepare_session(
        &self,
        session_id: tau_proto::SessionId,
        ordinary_path: PathBuf,
        restore_path: PathBuf,
        mode: SessionPreparationMode,
    ) -> Result<PreparedSessionStreams, PersistenceAdmissionError> {
        self.prepare_session_for_startup(
            session_id,
            ordinary_path,
            restore_path,
            mode,
            None,
            Vec::new(),
        )
    }

    /// Prepares canonical session streams with optional startup admission.
    pub(crate) fn prepare_session_for_startup(
        &self,
        session_id: tau_proto::SessionId,
        ordinary_path: PathBuf,
        restore_path: PathBuf,
        mode: SessionPreparationMode,
        startup: Option<super::preparation::SessionStartupAdmission>,
        overlay_ids: Vec<tau_proto::AgentId>,
    ) -> Result<PreparedSessionStreams, PersistenceAdmissionError> {
        let session_lease = self.register(
            StreamIdentity::Session(session_id.clone()),
            ordinary_path,
            StreamLifecycle::Preparing,
        )?;
        #[cfg(test)]
        pause_preparation_for_test(
            &self.shared,
            PreparationPauseCut::SessionPartiallyRegistered,
        );
        let restore_lease = match self.register(
            StreamIdentity::SessionRestore(session_id),
            restore_path,
            StreamLifecycle::Preparing,
        ) {
            Ok(lease) => lease,
            Err(error) => {
                self.unregister(&session_lease);
                return Err(error);
            }
        };
        #[cfg(test)]
        pause_preparation_for_test(&self.shared, PreparationPauseCut::SessionRegistered);
        let (reply, receive) = mpsc::sync_channel(1);
        let queued = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.available {
                state.commands.push_back(WorkerCommand::PrepareSession {
                    session: Arc::clone(&session_lease.identity),
                    restore: Arc::clone(&restore_lease.identity),
                    mode,
                    startup,
                    overlay_ids,
                    reply,
                });
                true
            } else {
                false
            }
        };
        if !queued {
            self.unregister(&session_lease);
            self.unregister(&restore_lease);
            return Err(PersistenceAdmissionError::Unavailable);
        }
        self.shared.wake.notify_one();
        match receive.recv() {
            Ok(Ok(PreparationResult::Session {
                previous_timer_stop,
                recovered,
            })) => Ok(PreparedSessionStreams {
                previous_timer_stop,
                session_lease,
                restore_lease,
                membership: recovered.membership,
                events: recovered.events,
                restore_events: recovered.restore_events,
                meta: recovered.meta,
                status: recovered.status,
            }),
            Ok(Ok(PreparationResult::Agent(_))) => {
                unreachable!("session preparation returns session records")
            }
            Ok(Err(error)) => {
                self.unregister(&session_lease);
                self.unregister(&restore_lease);
                Err(error)
            }
            Err(_) => {
                self.unregister(&session_lease);
                self.unregister(&restore_lease);
                Err(PersistenceAdmissionError::Unavailable)
            }
        }
    }

    /// Closes admissions and requests bounded worker-side handle release.
    pub fn release(
        &self,
        leases: &[PersistenceLease],
        timeout: Duration,
    ) -> Result<(), PersistenceAdmissionError> {
        self.begin_release(leases, timeout, ReleaseMode::Ordinary, None)?
            .wait()
    }

    /// Release the session's streams, recording an optional clean timer cut
    /// before the ordinary session lock is dropped. This also takes ownership
    /// of any exact individual agent retirements not handed back to the store.
    pub fn release_at_session_shutdown(
        &self,
        leases: &[PersistenceLease],
        timeout: Duration,
        timer_stop: Option<tau_proto::UnixMicros>,
    ) -> Result<(), PersistenceAdmissionError> {
        self.begin_release(leases, timeout, ReleaseMode::Shutdown, timer_stop)?
            .wait()
    }

    /// Releases handles and debts while retaining exact leases for maintenance.
    pub fn release_for_maintenance(
        &self,
        leases: &[PersistenceLease],
        timeout: Duration,
    ) -> Result<(), PersistenceAdmissionError> {
        self.begin_release(leases, timeout, ReleaseMode::Maintenance, None)?
            .wait()
    }

    /// Closes admission for one exact agent generation and schedules its drain.
    /// The caller can transfer the returned completion to a lifecycle worker.
    pub fn begin_agent_release(
        &self,
        lease: &PersistenceLease,
        timeout: Duration,
    ) -> Result<PendingAgentRelease, PersistenceAdmissionError> {
        if !matches!(lease.stream(), StreamIdentity::Agent(_)) {
            return Err(PersistenceAdmissionError::StaleLease);
        }
        Ok(PendingAgentRelease {
            lease: lease.clone(),
            drain: self.begin_release(
                std::slice::from_ref(lease),
                timeout,
                ReleaseMode::AgentRetirement,
                None,
            )?,
        })
    }

    fn begin_release(
        &self,
        leases: &[PersistenceLease],
        timeout: Duration,
        mode: ReleaseMode,
        timer_stop: Option<tau_proto::UnixMicros>,
    ) -> Result<PendingStreamRelease, PersistenceAdmissionError> {
        let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
            PersistenceAdmissionError::Lifecycle("release deadline overflow".to_owned())
        })?;
        let identities: Vec<_> = leases
            .iter()
            .map(|lease| Arc::clone(&lease.identity))
            .collect();
        ensure_unique_identities(&identities)?;
        let (reply, receive) = mpsc::sync_channel(1);
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.available {
                return Err(PersistenceAdmissionError::Unavailable);
            }
            for identity in &identities {
                if identity.owner_epoch != self.shared.owner_epoch
                    || !Weak::ptr_eq(&identity.shared, &Arc::downgrade(&self.shared))
                {
                    return Err(PersistenceAdmissionError::StaleLease);
                }
                let registered = state
                    .streams
                    .get(&identity.stream)
                    .filter(|stream| stream.generation == identity.generation)
                    .ok_or(PersistenceAdmissionError::StaleLease)?;
                let adopt = mode == ReleaseMode::Shutdown
                    && registered.individual_retirement
                    && matches!(
                        registered.lifecycle,
                        StreamLifecycle::Closing | StreamLifecycle::Released
                    );
                if !adopt
                    && !matches!(
                        registered.lifecycle,
                        StreamLifecycle::ReservedNewAgent
                            | StreamLifecycle::CreationQueued
                            | StreamLifecycle::Prepared
                            | StreamLifecycle::Poisoned
                            | StreamLifecycle::CreationFailed
                    )
                {
                    return Err(PersistenceAdmissionError::StaleLease);
                }
            }
            for identity in &identities {
                let registered = state
                    .streams
                    .get_mut(&identity.stream)
                    .expect("release set was prevalidated");
                registered.lifecycle = StreamLifecycle::Closing;
                registered.individual_retirement = mode == ReleaseMode::AgentRetirement;
            }
            let exclusive_cut =
                (mode == ReleaseMode::AgentRetirement).then_some(state.next_frame_token);
            state.commands.push_back(WorkerCommand::Release {
                exclusive_cut,
                timer_stop,
                identities: identities.clone(),
                deadline,
                reply,
            });
        }
        self.shared.wake.notify_one();
        Ok(PendingStreamRelease {
            shared: Arc::clone(&self.shared),
            receive,
            deadline,
            identities,
            finalize: matches!(mode, ReleaseMode::Ordinary | ReleaseMode::Shutdown),
        })
    }

    /// Claims read-only maintenance only after successful worker release.
    pub fn claim_maintenance(
        &self,
        leases: &[PersistenceLease],
    ) -> Result<(), PersistenceAdmissionError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let identities: Vec<_> = leases
            .iter()
            .map(|lease| Arc::clone(&lease.identity))
            .collect();
        ensure_unique_identities(&identities)?;
        for lease in leases {
            if lease.identity.owner_epoch != self.shared.owner_epoch
                || !Weak::ptr_eq(&lease.identity.shared, &Arc::downgrade(&self.shared))
            {
                return Err(PersistenceAdmissionError::StaleLease);
            }
            let registered = state
                .streams
                .get(&lease.identity.stream)
                .filter(|stream| {
                    stream.generation == lease.identity.generation
                        && stream.lifecycle == StreamLifecycle::Released
                        && !stream.individual_retirement
                })
                .ok_or(PersistenceAdmissionError::StaleLease)?;
            let _ = registered;
        }
        for lease in leases {
            let registered = state
                .streams
                .get_mut(&lease.identity.stream)
                .expect("maintenance set was prevalidated");
            registered.lifecycle = StreamLifecycle::Maintenance;
        }
        Ok(())
    }

    /// Finishes exact maintenance claims and releases their registry capacity.
    pub fn finish_maintenance(
        &self,
        leases: &[PersistenceLease],
    ) -> Result<(), PersistenceAdmissionError> {
        let identities: Vec<_> = leases
            .iter()
            .map(|lease| Arc::clone(&lease.identity))
            .collect();
        ensure_unique_identities(&identities)?;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        for identity in &identities {
            if identity.owner_epoch != self.shared.owner_epoch
                || !Weak::ptr_eq(&identity.shared, &Arc::downgrade(&self.shared))
            {
                return Err(PersistenceAdmissionError::StaleLease);
            }
            state
                .streams
                .get(&identity.stream)
                .filter(|stream| {
                    stream.generation == identity.generation
                        && stream.lifecycle == StreamLifecycle::Maintenance
                })
                .ok_or(PersistenceAdmissionError::StaleLease)?;
        }
        for identity in &identities {
            let registered = state
                .streams
                .remove(&identity.stream)
                .expect("maintenance set was prevalidated");
            state.ledger.streams -= 1;
            state.ledger.bytes = state
                .ledger
                .bytes
                .checked_sub(registered.registry_charge)
                .expect("maintenance registry charge exists");
        }
        report_capacity_recovered(&self.shared, &mut state);
        Ok(())
    }

    fn register(
        &self,
        stream: StreamIdentity,
        journal_path: PathBuf,
        lifecycle: StreamLifecycle,
    ) -> Result<PersistenceLease, PersistenceAdmissionError> {
        let key_charge = stream_charge(&stream);
        let directory_targets = directory_targets(&journal_path);
        let directory_charge = directory_targets
            .iter()
            .try_fold(
                directory_targets
                    .len()
                    .checked_mul(mem::size_of::<PathBuf>())
                    .ok_or(PersistenceAdmissionError::Full)?,
                |total, path| total.checked_add(path.capacity()),
            )
            .ok_or(PersistenceAdmissionError::Full)?;
        let registry_charge = key_charge
            .checked_mul(5)
            .and_then(|charge| charge.checked_add(journal_path.capacity()))
            .and_then(|charge| charge.checked_add(directory_charge))
            .and_then(|charge| charge.checked_add(mem::size_of::<RegisteredStream>()))
            .and_then(|charge| charge.checked_add(worker_persistent_stream_charge()))
            .ok_or(PersistenceAdmissionError::Full)?;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.available {
            return Err(PersistenceAdmissionError::Unavailable);
        }
        if state.streams.get(&stream).is_some_and(|registered| {
            registered.lifecycle == StreamLifecycle::Released && !registered.individual_retirement
        }) {
            let released = state
                .streams
                .remove(&stream)
                .expect("released registration exists");
            state.ledger.streams = state
                .ledger
                .streams
                .checked_sub(1)
                .expect("released stream permit exists");
            state.ledger.bytes = state
                .ledger
                .bytes
                .checked_sub(released.registry_charge)
                .expect("released registry charge exists");
            report_capacity_recovered(&self.shared, &mut state);
        }
        if state.streams.contains_key(&stream) {
            return Err(PersistenceAdmissionError::Full);
        }
        if state.ledger.streams >= self.shared.capacity.max_streams {
            report_capacity_full(&self.shared, &mut state, PersistenceCapacityLimit::Streams);
            return Err(PersistenceAdmissionError::Full);
        }
        if registry_charge
            > self
                .shared
                .capacity
                .max_bytes
                .saturating_sub(state.ledger.bytes)
        {
            report_capacity_full(&self.shared, &mut state, PersistenceCapacityLimit::Bytes);
            return Err(PersistenceAdmissionError::Full);
        }
        let generation = PersistenceGeneration(state.next_generation);
        state.next_generation = state.next_generation.checked_add(1).ok_or_else(|| {
            PersistenceAdmissionError::Lifecycle("stream generation exhausted".to_owned())
        })?;
        state.ledger.streams += 1;
        state.ledger.bytes += registry_charge;
        state.streams.insert(
            stream.clone(),
            RegisteredStream {
                individual_retirement: false,
                active_folds: 0,
                agent_io: Default::default(),
                readable_agent: None,
                generation,
                lifecycle,
                journal_path,
                pending_directory_targets: directory_targets.into(),
                directory_charge,
                registry_charge,
            },
        );
        Ok(PersistenceLease {
            identity: Arc::new(LeaseIdentity {
                shared: Arc::downgrade(&self.shared),
                owner_epoch: self.shared.owner_epoch,
                stream,
                generation,
            }),
        })
    }

    fn unregister(&self, lease: &PersistenceLease) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let remove = state
            .streams
            .get(&lease.identity.stream)
            .is_some_and(|registered| registered.generation == lease.identity.generation);
        if !remove {
            return;
        }
        let registered = state
            .streams
            .remove(&lease.identity.stream)
            .expect("checked registration exists");
        state.ledger.streams = state
            .ledger
            .streams
            .checked_sub(1)
            .expect("registration released once");
        state.ledger.bytes = state
            .ledger
            .bytes
            .checked_sub(registered.registry_charge)
            .expect("registry charge released once");
        report_capacity_recovered(&self.shared, &mut state);
    }
}

fn ensure_unique_identities(
    identities: &[Arc<LeaseIdentity>],
) -> Result<(), PersistenceAdmissionError> {
    for (index, identity) in identities.iter().enumerate() {
        if identities[..index]
            .iter()
            .any(|earlier| earlier.stream == identity.stream)
        {
            return Err(PersistenceAdmissionError::StaleLease);
        }
    }
    Ok(())
}

impl Drop for SemanticPersistenceOwner {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            // Only a normal Drop may attempt fresh FIFO work. A prior fail-stop
            // must stay terminal even if the worker has not observed it yet.
            state.shutting_down = state.available;
            state.available = false;
        }
        self.shared.wake.notify_all();
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = self
            .shared
            .wake
            .wait_timeout_while(state, Duration::from_millis(100), |state| {
                !state.worker_exited
            })
            .unwrap_or_else(|e| e.into_inner());
        let exited = state.worker_exited;
        drop(state);
        if exited && let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl PersistenceLease {
    /// Admits one bounded, coalescible session activity hint without blocking.
    pub(crate) fn try_touch_session(
        &self,
        last_touched: u64,
    ) -> Result<(), PersistenceAdmissionError> {
        if !matches!(self.identity.stream, StreamIdentity::Session(_)) {
            return Err(PersistenceAdmissionError::StaleLease);
        }
        let shared = self
            .identity
            .shared
            .upgrade()
            .ok_or(PersistenceAdmissionError::Unavailable)?;
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        validate_generation(
            &state,
            shared.owner_epoch,
            self.identity.owner_epoch,
            &self.identity.stream,
            self.identity.generation,
        )?;
        let prerequisite = state.last_admitted_frame;
        let prerequisite_written = prerequisite.map_or(Some(true), |prerequisite| {
            state
                .last_frame_disposition
                .filter(|(token, _)| *token == prerequisite)
                .map(|(_, written)| written)
        });
        if let Some(WorkerCommand::TouchSession {
            last_touched: retained,
            prerequisite: retained_prerequisite,
            prerequisite_written: retained_written,
            ..
        }) = state.commands.iter_mut().find(|command| {
            matches!(
                command,
                WorkerCommand::TouchSession { identity, .. }
                    if Arc::ptr_eq(identity, &self.identity)
            )
        }) {
            *retained = (*retained).max(last_touched);
            *retained_prerequisite = (*retained_prerequisite).max(prerequisite);
            if prerequisite >= *retained_prerequisite {
                *retained_written = prerequisite_written;
            }
        } else {
            if state.commands.len() >= shared.capacity.max_streams {
                return Err(PersistenceAdmissionError::Full);
            }
            state.commands.push_back(WorkerCommand::TouchSession {
                identity: Arc::clone(&self.identity),
                last_touched,
                prerequisite,
                prerequisite_written,
            });
        }
        drop(state);
        shared.wake.notify_one();
        Ok(())
    }

    /// Reserves one authoritative FIFO slot before serialized-size counting.
    pub(crate) fn try_reserve_frame(&self) -> Result<FrameReservation, PersistenceAdmissionError> {
        self.try_reserve_frame_with_output_headroom(false)
    }

    /// Incremental output cannot exhaust capacity needed to close tool rounds.
    /// This is an atomic lower ceiling, not a promise against unrelated
    /// producers.
    pub(crate) fn try_reserve_tool_output_frame(
        &self,
    ) -> Result<FrameReservation, PersistenceAdmissionError> {
        self.try_reserve_frame_with_output_headroom(true)
    }

    fn try_reserve_frame_with_output_headroom(
        &self,
        incremental_output: bool,
    ) -> Result<FrameReservation, PersistenceAdmissionError> {
        let shared = self
            .identity
            .shared
            .upgrade()
            .ok_or(PersistenceAdmissionError::Unavailable)?;
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        validate_generation(
            &state,
            shared.owner_epoch,
            self.identity.owner_epoch,
            &self.identity.stream,
            self.identity.generation,
        )?;
        if state.admissions_before_rejection != 0 {
            state.admissions_before_rejection -= 1;
        } else if state.rejected_admissions_remaining != 0 {
            state.rejected_admissions_remaining -= 1;
            report_capacity_full(&shared, &mut state, PersistenceCapacityLimit::Injected);
            return Err(PersistenceAdmissionError::Full);
        }
        // Default headroom covers 64 admitted streams' final projections and
        // control facts. Tiny test/deployment capacities retain half instead.
        let reserved_frames = if incremental_output {
            (shared.capacity.max_frames / 2).min(128)
        } else {
            0
        };
        let output_headroom_bytes = if incremental_output {
            (shared.capacity.max_bytes / 2).min(32 * 1024 * 1024)
        } else {
            0
        };
        if state.ledger.frames >= shared.capacity.max_frames.saturating_sub(reserved_frames) {
            report_capacity_full(&shared, &mut state, PersistenceCapacityLimit::Frames);
            return Err(PersistenceAdmissionError::Full);
        }
        state.ledger.frames += 1;
        let capacity_rejections_at_reservation = state.capacity_rejections;
        drop(state);
        Ok(FrameReservation {
            shared,
            identity: Arc::clone(&self.identity),
            capacity_rejections_at_reservation,
            transferred: false,
            output_headroom_bytes,
        })
    }
}

pub(super) fn validate_generation(
    state: &AdmissionState,
    expected_owner_epoch: u64,
    owner_epoch: u64,
    stream: &StreamIdentity,
    generation: PersistenceGeneration,
) -> Result<(), PersistenceAdmissionError> {
    if owner_epoch != expected_owner_epoch {
        return Err(PersistenceAdmissionError::StaleLease);
    }
    if !state.available {
        return Err(PersistenceAdmissionError::Unavailable);
    }
    let registered = state
        .streams
        .get(stream)
        .ok_or(PersistenceAdmissionError::StaleLease)?;
    if registered.generation != generation {
        return Err(PersistenceAdmissionError::StaleLease);
    }
    match registered.lifecycle {
        StreamLifecycle::Prepared
        | StreamLifecycle::ReservedNewAgent
        | StreamLifecycle::CreationQueued => Ok(()),
        lifecycle => Err(lifecycle_admission_error(lifecycle)),
    }
}

fn lifecycle_admission_error(lifecycle: StreamLifecycle) -> PersistenceAdmissionError {
    match lifecycle {
        StreamLifecycle::Poisoned => PersistenceAdmissionError::Poisoned,
        StreamLifecycle::CreationFailed => PersistenceAdmissionError::CreationFailed,
        StreamLifecycle::Preparing => PersistenceAdmissionError::NotPrepared,
        StreamLifecycle::Closing | StreamLifecycle::Released | StreamLifecycle::Maintenance => {
            PersistenceAdmissionError::StaleLease
        }
        StreamLifecycle::Prepared
        | StreamLifecycle::ReservedNewAgent
        | StreamLifecycle::CreationQueued => {
            unreachable!("admissible lifecycle handled before error conversion")
        }
    }
}

fn stream_charge(stream: &StreamIdentity) -> usize {
    match stream {
        StreamIdentity::Agent(id) => id.as_str().len(),
        StreamIdentity::Session(id) | StreamIdentity::SessionRestore(id) => id.as_str().len(),
    }
}

fn internal_job_charge(registered: &RegisteredStream) -> usize {
    worker_internal_charge(
        registered.journal_path.capacity(),
        registered.pending_directory_targets.len(),
    )
}

fn worker_persistent_stream_charge() -> usize {
    super::worker::worker_persistent_stream_charge()
}

fn directory_targets(journal_path: &std::path::Path) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    let mut current = journal_path.parent();
    while let Some(path) = current {
        let normalized = if path.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            path.to_path_buf()
        };
        if targets.last() == Some(&normalized) {
            break;
        }
        targets.push(normalized);
        let parent = path.parent();
        if parent == Some(path) {
            break;
        }
        current = parent;
    }
    targets
}

pub(crate) fn invalidate_worker(shared: &Weak<Shared>) {
    if let Some(shared) = shared.upgrade() {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.available = false;
        let detached = std::mem::take(&mut state.commands);
        if !state.shutting_down {
            push_failure(
                &mut state,
                shared.capacity.max_frames,
                None,
                PersistenceFailureKind::WorkerExit,
            );
        }
        drop(state);
        // Disconnect every queued waiter outside the admission mutex.
        drop(detached);
        shared.wake.notify_all();
        notify_operational(&shared);
    }
}

#[cfg(test)]
fn preparation_command_count(commands: &VecDeque<WorkerCommand>) -> usize {
    commands
        .iter()
        .filter(|command| {
            matches!(
                command,
                WorkerCommand::PrepareRoot { .. }
                    | WorkerCommand::PrepareAgent { .. }
                    | WorkerCommand::PrepareSession { .. }
            )
        })
        .count()
}

#[cfg(test)]
pub(super) fn pause_preparation_for_test(shared: &Shared, cut: PreparationPauseCut) {
    let mut state = shared
        .preparation_pause
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if state.armed != Some(cut) {
        return;
    }
    state.reached = true;
    shared.preparation_pause.wake.notify_all();
    while !state.released {
        state = shared
            .preparation_pause
            .wake
            .wait(state)
            .unwrap_or_else(|error| error.into_inner());
    }
    state.armed = None;
}

pub(crate) fn report_failure(
    shared: &Shared,
    identity: Option<Arc<LeaseIdentity>>,
    kind: PersistenceFailureKind,
) {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    push_failure(&mut state, shared.capacity.max_frames, identity, kind);
    drop(state);
    shared.wake.notify_all();
    notify_operational(shared);
}

/// Publishes an unprovable rollback and poisons its matching generation at one
/// admission-state cut.
pub(crate) fn report_rollback_failure_and_poison(shared: &Shared, identity: Arc<LeaseIdentity>) {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(registered) = state.streams.get_mut(&identity.stream)
        && registered.generation == identity.generation
    {
        registered.lifecycle = StreamLifecycle::Poisoned;
    }
    push_failure(
        &mut state,
        shared.capacity.max_frames,
        Some(identity),
        PersistenceFailureKind::Rollback,
    );
    drop(state);
    shared.wake.notify_all();
    notify_operational(shared);
}

/// Returns the unreserved portion of the aggregate byte ceiling.
fn available_bytes(shared: &Shared, state: &AdmissionState) -> usize {
    let maximum = shared.capacity.max_bytes;
    #[cfg(any(test, feature = "test-persistence"))]
    let maximum = state.byte_capacity_for_test.unwrap_or(maximum);
    maximum.saturating_sub(state.ledger.bytes)
}

/// Records the first full edge until worker progress makes capacity available.
pub(crate) fn report_capacity_full(
    shared: &Shared,
    state: &mut AdmissionState,
    limit: PersistenceCapacityLimit,
) {
    state.capacity_rejections = state
        .capacity_rejections
        .checked_add(1)
        .expect("capacity rejection generation exhausted");
    if state.capacity_pressure.is_none() {
        let pressure = PersistenceCapacityPressure {
            limit,
            usage: usage(&state.ledger),
        };
        state.capacity_pressure = Some(pressure);
        state.capacity_full_pending = Some(pressure);
        notify_operational(shared);
    }
}

/// Records that worker disposal freed capacity after a reported full edge.
pub(crate) fn report_capacity_recovered(shared: &Shared, state: &mut AdmissionState) {
    if state.capacity_pressure.take().is_some() {
        state.capacity_recovered = Some(usage(&state.ledger));
        state.recovery_in_progress = true;
        notify_operational(shared);
    }
    if state.recovery_in_progress && state.ledger.frames == 0 {
        state.recovery_in_progress = false;
        state.capacity_drained = Some(usage(&state.ledger));
        notify_operational(shared);
    }
}

fn usage(ledger: &ResourceLedger) -> PersistenceUsage {
    PersistenceUsage {
        frames: ledger.frames,
        bytes: ledger.bytes,
        streams: ledger.streams,
    }
}

pub(super) fn notify_operational(shared: &Shared) {
    if shared.operational_wake_pending.swap(true, Ordering::AcqRel) {
        return;
    }
    let wake = shared
        .operational_wake
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    if let Some(wake) = wake {
        wake();
    }
}

fn push_failure(
    state: &mut AdmissionState,
    capacity: usize,
    identity: Option<Arc<LeaseIdentity>>,
    kind: PersistenceFailureKind,
) {
    if capacity == 0 {
        return;
    }
    #[cfg(test)]
    if kind == PersistenceFailureKind::Rollback {
        state.rollback_failure_lifecycle_at_publication = identity.as_ref().and_then(|identity| {
            state
                .streams
                .get(&identity.stream)
                .filter(|registered| registered.generation == identity.generation)
                .map(|registered| registered.lifecycle)
        });
    }
    if state.failures.len() == capacity {
        state.failures.pop_front();
    }
    state
        .failures
        .push_back(PersistenceFailure { identity, kind });
}
