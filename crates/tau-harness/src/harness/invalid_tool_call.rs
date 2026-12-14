//! Best-effort local diagnostics at live rejection sites, before dispatch.
//! Keep untrusted names, provider IDs and validation errors out of the sink.

use tau_config::settings::Codemode;
use tau_proto::{AgentId, ToolCallId, ToolCallRef, ToolName};

use super::Harness;

/// Which contract rejected the invocation. A lookup failure alone isn't
/// conclusive: the registration or caller's authority may have changed.
pub(crate) enum Rejection<'a> {
    NestedLookup(&'a ToolName),
    BadName,
    CancelSelector,
    PatchShape,
    NestedSchema,
    OuterLookup(&'a ToolName),
    OuterSchema,
}

impl Harness {
    /// Correlate each attempt with its enclosing provider declaration. Nested
    /// failures before enqueue have no child request or terminal of their own.
    pub(crate) fn observe_invalid_call(
        &self,
        cid: &AgentId,
        outer: &ToolCallId,
        call: Option<ToolCallRef>,
        rejection: Rejection<'_>,
    ) {
        let runtime = &self.prompt_coordination.prompt_runtime;
        let (Some(call), Some(prompt), Some(agent)) = (
            call,
            runtime.tool_call_prompt(outer),
            self.agent_runtime.agent_registry.agents.get(cid),
        ) else {
            return;
        };
        if !self.session_runtime.storage_mode.is_durable()
            || agent.identity.persistence.is_ephemeral()
            || agent
                .identity
                .agent_id
                .as_ref()
                .is_none_or(|id| self.agent_is_ephemeral(id))
            || !runtime.tool_specs.contains_key(prompt)
        {
            return;
        }
        let mode = self.prompt_codemode(prompt);
        let (layer, reason) = match rejection {
            Rejection::NestedLookup(name) => {
                if self.frozen_tool_spec_for_prompt(name, prompt).is_some() {
                    return;
                }
                ("nested", "absent_from_snapshot")
            }
            Rejection::BadName => ("nested", "bad_name"),
            Rejection::CancelSelector => ("nested", "cancel_selector"),
            Rejection::PatchShape => ("nested", "patch_shape"),
            Rejection::NestedSchema => ("nested", "schema"),
            Rejection::OuterLookup(name) => match self.frozen_tool_spec_for_prompt(name, prompt) {
                None => ("outer", "absent_from_snapshot"),
                Some(spec) if !self.direct_tool(mode, spec) => ("outer", "nested_only"),
                Some(_) => return,
            },
            Rejection::OuterSchema => ("outer", "schema"),
        };
        let mode = match mode {
            Codemode::Disabled => "traditional",
            Codemode::ExecOnly => "exec_only",
            Codemode::Hybrid => "hybrid",
        };
        tracing::info!(
            target: "tau_harness::invalid_tool_call",
            parent: None,
            "invalid_tool_call_v1:{layer}:{mode}:{reason}:{}:{}",
            call.declaration, call.item_index
        );
    }
}
