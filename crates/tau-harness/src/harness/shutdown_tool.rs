//! Runtime custody for the opt-in agent shutdown request.

use tau_proto::{AgentId, ToolCallId, ToolName, ToolResult, ToolResultKind};

use super::Harness;
use crate::event::ShutdownCause;
use crate::shutdown_tool::SHUTDOWN_TOOL_NAME;

impl Harness {
    /// Prepare shutdown only under the calling agent's live role policy.
    pub(crate) fn prepare_agent_shutdown(
        &mut self,
        cid: &AgentId,
        call_id: &ToolCallId,
    ) -> Result<(), &'static str> {
        let name = ToolName::new(SHUTDOWN_TOOL_NAME);
        if !self
            .resolve_enabled_tool_spec_for_agent(&name, cid)
            .is_some_and(|spec| spec.name == name)
        {
            return Err("The current role does not enable `shutdown`.");
        }
        if self.ui_runtime.shutdown_requested
            || self.tool_routing.tool_runtime.agent_shutdown_call.is_some()
        {
            return Err("Session shutdown has already been requested.");
        }
        self.tool_routing.tool_runtime.agent_shutdown_call = Some(call_id.clone());
        Ok(())
    }

    /// Select canonical teardown only once the owned success commits.
    pub(super) fn apply_committed_agent_shutdown(&mut self, result: &ToolResult) {
        if result.kind == ToolResultKind::Final
            && self.tool_routing.tool_runtime.agent_shutdown_call.as_ref() == Some(&result.call_id)
        {
            self.tool_routing.tool_runtime.agent_shutdown_call = None;
            if !self.ui_runtime.shutdown_requested {
                self.request_canonical_shutdown(ShutdownCause::AgentToolRequest);
            }
        }
    }

    /// Check whether this run is ending at an agent's successful tool result.
    pub(super) fn agent_shutdown_requested(&self) -> bool {
        self.ui_runtime.shutdown_cause == Some(ShutdownCause::AgentToolRequest)
    }
}
