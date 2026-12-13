//! Input boundary shared by the CLI and session-authorized projections.

use tau_core::{AgentJournalSnapshot, AgentStoreError, PersistedAgentEvent};
use tau_proto::AgentId;

/// Selection of one declaration and its terminal payload in a tools trace.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CallVisibility {
    /// Skip the entire call before rendering its arguments.
    Omit,
    /// Keep the declaration, outcome and timing but suppress terminal data.
    WithoutOutput,
    /// Render the call according to the requested trace mode.
    Include,
}

/// A repeatable stream over the same finite selection for every projection
/// pass.
pub(super) trait TraceSource {
    /// Whether this declaration can be rendered, checked before argument
    /// conversion.
    fn call_visibility(
        &self,
        _reference: tau_proto::ToolCallRef,
        _tool: &tau_proto::ToolName,
    ) -> CallVisibility {
        CallVisibility::Include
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
