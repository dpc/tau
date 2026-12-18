//! Typed synchronous preparation results and worker commands.

use std::sync::Arc;
use std::sync::mpsc::SyncSender;

use super::identity::{LeaseIdentity, PersistenceLease};
use super::owner::{FrameAdmissionToken, PersistenceAdmissionError};

/// Canonical session launch authority used during preparation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPreparationMode {
    /// Start a fresh runtime, continuing any valid same-ID journal.
    New,
    /// Establish a new canonical session only when its directory is absent.
    Create,
    /// Resume valid existing state or atomically establish an absent session.
    CreateOrResume,
    /// Require and validate the existing canonical manifest and streams.
    Resume,
}

/// Durable lifecycle selected while preparing one session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPreparationStatus {
    /// The preparation atomically established new canonical state.
    Created,
    /// The preparation validated and resumed existing canonical state.
    Resumed,
    /// A selected incompatible generation was detached before fresh creation.
    Reset {
        /// Original writer revision, or absent for recognized legacy state.
        previous_protocol: Option<tau_proto::ProtocolVersion>,
    },
}

/// Selected-session startup admission, performed before any agent rehydration.
#[derive(Clone, Debug)]
pub struct SessionStartupAdmission {
    /// Shared agent root to inspect only for this session's loaded members.
    pub agents_dir: std::path::PathBuf,
    /// Explicit operator permission to discard legacy or older-major sessions.
    pub reset_incompatible: bool,
}

/// Strictly recovered existing durable agent stream.
pub struct PreparedAgentStream {
    /// Generation-bound admission authority.
    pub lease: PersistenceLease,
    /// Longest valid recovered durable prefix.
    pub events: Vec<crate::PersistedAgentEvent>,
}

/// Strictly prepared ordinary and restore streams for one session.
pub struct PreparedSessionStreams {
    /// Optional one-use timer shutdown clock consumed on true resume.
    pub previous_timer_stop: Option<tau_proto::UnixMicros>,
    /// Ordinary-session generation-bound admission authority.
    pub session_lease: PersistenceLease,
    /// Restore-journal generation-bound admission authority.
    pub restore_lease: PersistenceLease,
    /// Full durable membership validated before publishing either stream.
    pub(crate) membership: crate::SessionMembership,
    /// Strictly recovered ordinary-session prefix.
    pub events: Vec<crate::PersistedSessionEvent>,
    /// Strictly recovered restore prefix.
    pub restore_events: Vec<crate::PersistedSessionEvent>,
    /// Canonical manifest loaded or created during preparation.
    pub meta: crate::SessionMeta,
    /// Durable lifecycle selected at the atomic directory boundary.
    pub status: SessionPreparationStatus,
}

/// Result returned across the worker preparation handoff.
pub(crate) enum PreparationResult {
    /// One prepared agent stream and its recovered records.
    Agent(Vec<crate::PersistedAgentEvent>),
    /// Both prepared session streams, records, and canonical manifest.
    Session {
        /// Last recorded clean stop for the timer scheduler.
        previous_timer_stop: Option<tau_proto::UnixMicros>,
        /// Validated durable state, including any hidden predecessor.
        recovered: Box<RecoveredSession>,
    },
}

/// Session recovery result before installing generation-bound leases.
pub(crate) struct RecoveredSession {
    /// Validated durable fold.
    pub membership: crate::SessionMembership,
    /// Ordinary-session records.
    pub events: Vec<crate::PersistedSessionEvent>,
    /// Restore-journal records.
    pub restore_events: Vec<crate::PersistedSessionEvent>,
    /// Canonical manifest authority.
    pub meta: crate::SessionMeta,
    /// Durable lifecycle selected by preparation.
    pub status: SessionPreparationStatus,
}

/// Typed synchronous lifecycle work executed only by the filesystem worker.
pub(crate) enum WorkerCommand {
    /// Creates and synchronizes one canonical store root before registration.
    PrepareRoot {
        /// Canonical store root.
        path: std::path::PathBuf,
        /// Synchronous preparation result.
        reply: SyncSender<Result<(), PersistenceAdmissionError>>,
    },
    /// Strictly recover and acquire one existing durable agent.
    PrepareAgent {
        /// Exact generation being prepared.
        identity: Arc<LeaseIdentity>,
        /// Creation observation required for a historical reopen.
        expected_creation: Option<super::HistoricalCreation>,
        /// First FIFO frame excluded from a historical reopen's drain.
        exclusive_cut: Option<FrameAdmissionToken>,
        /// Bounded reply channel.
        reply: SyncSender<Result<PreparationResult, PersistenceAdmissionError>>,
    },
    /// Create or strictly resume both canonical session streams.
    PrepareSession {
        /// Exact ordinary-session generation.
        session: Arc<LeaseIdentity>,
        /// Exact restore generation.
        restore: Arc<LeaseIdentity>,
        /// New-versus-resume manifest authority.
        mode: SessionPreparationMode,
        /// Process-local IDs that must not alias recovered members.
        overlay_ids: Vec<tau_proto::AgentId>,
        /// Optional selected-session preflight and reset authority.
        startup: Option<SessionStartupAdmission>,
        /// Bounded reply channel.
        reply: SyncSender<Result<PreparationResult, PersistenceAdmissionError>>,
    },
    /// Coalesces a lossy session activity hint for deadline-driven writeback.
    TouchSession {
        /// Exact ordinary-session generation.
        identity: Arc<LeaseIdentity>,
        /// Monotonic maximum wall-clock hint.
        last_touched: u64,
        /// Highest authoritative frame admitted before this hint.
        prerequisite: Option<FrameAdmissionToken>,
        /// Known disposition when the frame completed before touch admission.
        prerequisite_written: Option<bool>,
    },
    /// Releases exact generations after all earlier authoritative frames.
    Release {
        /// First FIFO token excluded from a single live agent's drain.
        exclusive_cut: Option<FrameAdmissionToken>,
        /// Timer shutdown cut, only on explicit orderly session teardown.
        timer_stop: Option<tau_proto::UnixMicros>,
        /// Exact capabilities to release together.
        identities: Vec<Arc<LeaseIdentity>>,
        /// One absolute deadline covering queueing, debt and scoped guard
        /// drain.
        deadline: std::time::Instant,
        /// Bounded reply channel.
        reply: SyncSender<Result<(), PersistenceAdmissionError>>,
    },
    /// Acknowledges only after every earlier frame and durability debt drains.
    #[cfg(any(test, feature = "test-persistence"))]
    DurabilityBarrier {
        /// One-shot deterministic test reply.
        reply: SyncSender<Result<(), PersistenceAdmissionError>>,
    },
}
