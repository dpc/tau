//! Session binding, persistence, and lifecycle runtime ownership.

use std::fmt::{Display as FmtDisplay, LowerHex as FmtLowerHex};

use super::*;

/// Process-local authority generation for the active harness session binding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SessionGeneration(u64);

impl SessionGeneration {
    /// Reconstructs a generation in focused state-machine tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn from_raw(value: u64) -> Self {
        Self(value)
    }

    /// Advances the session generation while preserving scalar saturation.
    #[must_use]
    pub(crate) const fn saturating_next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl std::fmt::Display for SessionGeneration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        FmtDisplay::fmt(&self.0, formatter)
    }
}

impl std::fmt::LowerHex for SessionGeneration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        FmtLowerHex::fmt(&self.0, formatter)
    }
}

/// Harness storage plus the active session's binding and lifecycle state.
pub(crate) struct SessionRuntimeState {
    /// Exact writer lifecycle for durably unloaded local agents.
    pub(super) retired_storage: super::retired_agent_storage::RetiredAgentStorage,
    /// Report derivations awaiting off-loop identity classification.
    pub(super) message_routing: super::message_routing::MessageRouting,
    /// Pending bounded history reads and their accepted-suffix ownership.
    pub(crate) history: super::history_runtime::HistoryRuntime,
    /// Unique lifecycle owner for every durable semantic stream.
    pub(crate) persistence_owner: Option<std::sync::Arc<tau_core::SemanticPersistenceOwner>>,
    /// Runtime state directory for this harness.
    pub(crate) state_dir: PathBuf,
    /// Session membership store.
    pub(crate) store: SessionStore,
    /// Per-agent transcript store.
    pub(crate) agent_store: AgentStore,
    /// Harness-wide immutable storage policy.
    pub(crate) storage_mode: crate::HarnessStorageMode,
    /// Whether filesystem-routed socket clients require exact session
    /// admission.
    pub(crate) exact_socket_session_required: bool,
    /// Absolute canonical startup project root.
    pub(crate) project_root: PathBuf,
    /// Immutable session binding for this daemon lifetime.
    pub(crate) current_session_id: SessionId,
    /// Monotonic generation of session-owned working state.
    pub(crate) current_session_generation: SessionGeneration,
    /// Reason associated with the active session binding.
    pub(crate) current_session_start_reason: tau_proto::SessionStartReason,
    /// Actual live or snapshot recipients while initializing. `Some`, even
    /// empty, witnesses bus commit; `None` before commit and after startup.
    pub(super) session_started_delivered: Option<HashSet<tau_proto::ConnectionId>>,
    /// Original start clock for the immutable binding, even when main loads
    /// later.
    pub(crate) binding_started_at: Option<tau_proto::UnixMicros>,
    /// One protected publication is queued or awaiting an interception reply.
    pub(crate) publishing_timer_presets: bool,
    /// Only a persistence-capacity-ready wake retries rejected timer
    /// admissions.
    pub(crate) retry_timer_presets: bool,
    /// Config captured at the real start edge; consumed only by the session
    /// main.
    pub(crate) pending_timer_presets:
        std::collections::BTreeMap<String, tau_proto::timer_preset::TimerPreset>,
    /// Whether the active binding's terminal shutdown fact was published.
    pub(crate) shutdown_published: bool,
    /// Buffered lifecycle messages for the next interaction outcome.
    pub(crate) lifecycle_messages: Vec<String>,
    /// Acceptance order for visible user interactions.
    pub(crate) user_interaction_order: HashMap<String, u64>,
    /// Next process-local visible interaction ordinal.
    pub(crate) next_user_interaction_order: u64,
    /// Current session initialization turn state.
    pub(crate) turn_state: TurnState,
    /// Session-owned working state cleared during terminal shutdown.
    pub(crate) current_session_state: CurrentSessionState,
}
