use std::collections::{HashMap, HashSet};

use tau_proto::{AgentPromptId, ConnectionId, ToolInvocationPolicy, ToolName};

use crate::harness::channel_route::DirectMessage;
use crate::harness::codemode_routing::PrintGrant;

/// Policy inputs for ordinary aliases selected against scoped declarations.
pub(in crate::harness) struct ScopedSelection {
    /// Internal winners, including generic fallbacks.
    pub(in crate::harness) names: HashSet<ToolName>,
    /// Model metadata may change independently of the model ID.
    pub(in crate::harness) model_tags: Vec<tau_proto::ModelTag>,
}

/// Connection and invocation authority frozen with the effective prompt tools.
#[derive(Default)]
pub(in crate::harness) struct PromptToolRouting {
    /// The direct/nested split outlives provider completion and model switches.
    pub(in crate::harness) codemode:
        HashMap<AgentPromptId, tau_config::settings::CodemodeSelection>,
    /// Hidden grants by configured instance, never added to callable tools.
    pub(in crate::harness) direct_messages: HashMap<AgentPromptId, HashMap<String, DirectMessage>>,
    /// Exact chosen connections for aliases participating in scoped selection.
    pub(in crate::harness) backing_tool_connections:
        HashMap<AgentPromptId, HashMap<ToolName, ConnectionId>>,
    /// Dispatch-time selection for nested calls subject to live role checks.
    pub(in crate::harness) ordinary_scoped: HashMap<AgentPromptId, ScopedSelection>,
    /// Generated signatures and generic ordered streams (even with explicit
    /// signatures) depend on the registering connection's Hello. Direct
    /// reconnect behavior is independent.
    pub(in crate::harness) automatic_exec_connections:
        HashMap<AgentPromptId, HashMap<ToolName, ConnectionId>>,
    /// Private sandbox image authority lives as long as the frozen tools.
    pub(in crate::harness) print_grants: HashMap<(AgentPromptId, tau_proto::ToolMedia), PrintGrant>,
    /// Hidden ordinary-tool invocation policies frozen with each prompt.
    pub(in crate::harness) tool_invocation_policies:
        HashMap<AgentPromptId, HashMap<ToolName, ToolInvocationPolicy>>,
}

impl PromptToolRouting {
    /// Retire routing state for a prompt whose tool snapshot is being removed.
    pub(super) fn remove(&mut self, prompt_id: &AgentPromptId) {
        self.direct_messages.remove(prompt_id);
        self.codemode.remove(prompt_id);
        self.ordinary_scoped.remove(prompt_id);
        self.backing_tool_connections.remove(prompt_id);
        self.automatic_exec_connections.remove(prompt_id);
        for media in [tau_proto::ToolMedia::Image, tau_proto::ToolMedia::Audio] {
            self.print_grants.remove(&(prompt_id.clone(), media));
        }
        self.tool_invocation_policies.remove(prompt_id);
    }
}
