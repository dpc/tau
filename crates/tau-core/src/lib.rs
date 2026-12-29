//! Core event bus, routing, and connection abstractions.
//!
//! This crate keeps transport details outside the routing layer. Stdio, Unix
//! socket, and in-memory test clients can all plug into the same bus through a
//! small [`ConnectionSink`] interface.

mod action_registry;
mod agent_checkpoint;
mod agent_retention;
mod agent_store;
mod bus;
mod compaction_chain_view;
mod connection;
mod journal_event;
mod memory;
mod record_log;
pub use record_log::encoded_size_with_limit;
mod retained_items;
mod semantic_persistence;
pub use retained_items::RetainedItems;
mod paged;
use paged::Paged;
mod agent_nodes;
pub use agent_nodes::AgentNodes;
mod session;
pub mod session_detach;
mod session_store;
mod tool_registry;

#[cfg(test)]
mod tests;

pub use action_registry::{
    ActionProviderSchema, ActionRegistry, ActionRegistryError, ActionRouteError,
};
pub use agent_checkpoint::{
    AgentCheckpoint, AgentJournalCheckpoint, AgentListEntry, AgentListIdentity, AgentListStatus,
    AgentSummary, list_agent_entries, replay_staged_agent,
};
pub use agent_retention::latest_agent_record_timestamp;
pub use agent_store::{
    AgentAppendOutcome, AgentCreationFacts, AgentCreationFactsBudget,
    AgentCreationFactsBudgetExceeded, AgentEventHistory, AgentIdentityProbe, AgentJournalReader,
    AgentJournalSnapshot, AgentPersistenceMode, AgentPreparation, AgentStore, AgentStoreError,
    PrefetchedAgentHistory, RecoveredAgent, agent_is_locked, read_agent_creation_record,
    retired_agent_tombstone, retired_agents_dir,
};
pub use bus::{DeliveryOutcomeCount, EventBus};
pub use compaction_chain_view::{
    CompactionChainCompletion, CompactionChainElapsed, CompactionChainEstimatedCost,
    CompactionChainView,
};
pub use connection::{
    AllowAll, Connection, ConnectionMetadata, ConnectionOrigin, ConnectionSendError,
    ConnectionSink, DeliveryFailure, PendingConnectionMetadata, RouteError, RouteReport,
    RoutedFrame, SharedConsumerId, SharedDeliveryGroup, SharedDeliveryTarget, VisibilityFilter,
};
pub use memory::{MemoryInbox, memory_connection};
#[cfg(any(test, feature = "test-persistence"))]
pub use semantic_persistence::DurabilityBarrierOutcome;
pub use semantic_persistence::{
    AgentHistoryPrefix, PendingAgentRelease, PersistenceAdmissionError, PersistenceCapacity,
    PersistenceCapacityLimit, PersistenceCapacityPressure, PersistenceFailure,
    PersistenceFailureKind, PersistenceGeneration, PersistenceLease, PersistenceOperationalStatus,
    PersistenceUsage, PreparedAgentStream, PreparedSessionStreams, ReleasedAgent,
    SemanticPersistenceOwner, SessionPreparationMode, SessionPreparationStatus,
    SessionStartupAdmission, StreamIdentity, admit_read_only_journal_directory,
    create_state_directory,
};
pub use session::{
    ActiveProviderWindow, AgentEntry, AgentEventParent, AgentEventValidationError,
    AgentJournalFoldSemantics, AgentMessageDirection, AgentMetadataEntry, AgentNode,
    AgentTraceOrigin, AgentTree, BackgroundToolCallState, BackgroundToolCompletion,
    BackgroundToolPlaceholder, InferenceDispatchRecovery, ManualCompactionOutcome,
    ManualCompactionRecovery, NodeId, OutputLengthContinuationRecovery, OutputLengthDormantRepair,
    OutputLengthTerminalIncomplete, PersistedAgentEvent, PersistedAgentEventSeq,
    PersistedEventSource, ReactiveCompactionProgress, SessionMeta, StandaloneCompactionRecovery,
    validate_inline_provider_image, validate_provider_image_reference, validate_provider_media,
};
pub use session_store::{
    AppendOutcome, PersistedSessionEvent, PersistedSessionEventSeq, SessionMembership,
    SessionPersistenceMode, SessionRetentionReferences, SessionStore, SessionStoreError,
    list_session_metas, read_session_ever_loaded_agents, session_is_locked,
    visit_bounded_session_history,
};
pub use tau_proto::{
    ToolArgumentRepair, ToolArgumentValidationError, repair_tool_arguments, tool_example_hint,
    validate_tool_arguments, validate_tool_examples,
};
pub use tool_registry::{
    RegisterToolReport, ToolProvider, ToolProviderKind, ToolRegistration, ToolRegistrationError,
    ToolRegistry, ToolRouteError, ToolRouteReport, ToolRouteTarget,
};
