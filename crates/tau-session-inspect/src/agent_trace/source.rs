//! Input boundary shared by the CLI and session-authorized projections.

use tau_core::{AgentJournalSnapshot, AgentStoreError, PersistedAgentEvent};
use tau_proto::AgentId;

/// A repeatable stream over the same finite selection for every projection
/// pass.
pub(super) trait TraceSource {
    /// Whether this declaration can be rendered, checked before argument
    /// conversion.
    fn render_call(&self, _reference: tau_proto::ToolCallRef) -> bool {
        true
    }
    /// Identities in the selected workflow.
    fn agent_ids(&self) -> impl Iterator<Item = &AgentId>;
    /// Read selected occurrences without renumbering their journal references.
    fn records(
        &self,
        id: &AgentId,
    ) -> Result<impl Iterator<Item = Result<PersistedAgentEvent, AgentStoreError>>, AgentStoreError>;
}

impl TraceSource for AgentJournalSnapshot {
    fn agent_ids(&self) -> impl Iterator<Item = &AgentId> {
        self.agent_ids()
    }
    fn records(
        &self,
        id: &AgentId,
    ) -> Result<impl Iterator<Item = Result<PersistedAgentEvent, AgentStoreError>>, AgentStoreError>
    {
        self.records(id)
    }
}
