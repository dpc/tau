//! Lifecycle-owned asynchronous semantic journal persistence.
//!
//! This module is the sole mutable filesystem owner for live semantic streams.
//! Stores prevalidate exact records and use a generation-bound lease to enqueue
//! one FIFO frame before completing an exclusive incremental in-memory fold.

/// Creation evidence available for non-startup recovery under the writer lock.
#[derive(Clone, Copy)]
pub(crate) enum HistoricalCreation {
    /// Historical membership persisted only the immutable agent id.
    ById,
    /// Same-process retirement retained the exact observation as well.
    Exact(tau_proto::ObservationId),
}

mod agent_history_prefix;
mod agent_io_guard;
mod agent_load;
mod backend;
mod capacity;
pub(crate) mod fold_memory;
mod identity;
mod journal_provenance;
mod owner;
mod preparation;
mod root;
mod worker;

pub use agent_history_prefix::AgentHistoryPrefix;
pub use capacity::PersistenceCapacity;
pub use identity::{PersistenceGeneration, PersistenceLease, StreamIdentity};
pub(crate) use journal_provenance::admit_read_only_agent_journal;
pub use journal_provenance::admit_read_only_journal_directory;
#[cfg(any(test, feature = "test-persistence"))]
pub use owner::DurabilityBarrierOutcome;
pub use owner::{
    PendingAgentRelease, PersistenceAdmissionError, PersistenceCapacityLimit,
    PersistenceCapacityPressure, PersistenceFailure, PersistenceFailureKind,
    PersistenceOperationalStatus, PersistenceUsage, ReleasedAgent, SemanticPersistenceOwner,
};
pub(crate) use owner::{RetentionCharge, StagedFrame};
pub use preparation::{
    PreparedAgentStream, PreparedSessionStreams, SessionPreparationMode, SessionPreparationStatus,
    SessionStartupAdmission,
};
pub use root::create_state_directory;
pub(crate) use worker::AgentCheckpointCandidate;

#[cfg(test)]
mod tests;
