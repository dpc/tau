//! Discovery user messages join existing inference, never creating activation.

use super::*;

impl Harness {
    /// Deduplicate discovery per agent and workdirs within the selected
    /// context.
    pub(super) fn discovery_context_delta(
        &self,
        cid: &AgentId,
    ) -> Option<tau_proto::DiscoveryContextDelivery> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(agent.identity.agent_id.as_deref()?)?;
        let current = tree
            .initialization_context()
            .map_or(&[][..], |init| init.discovery_items.as_slice());
        let receipts = tree.discovery_context_receipts(agent.identity.head);
        let workdirs = self
            .workdirs_for_inference(cid, agent)
            .into_iter()
            .filter(|current| {
                receipts
                    .iter()
                    .rev()
                    .flat_map(|r| &r.workdirs)
                    .find(|seen| seen.publisher == current.publisher)
                    != Some(current)
            })
            .collect::<Vec<_>>();
        let scope = current
            .iter()
            .map(tau_proto::DiscoveryContextItem::reference)
            .collect::<Vec<_>>();
        let mut items = Vec::new();
        let mut updated = Vec::new();
        let announced = tree.announced_discovery_versions();
        for item in current {
            let previous = announced.get(item.identity.as_str()).map(String::as_str);
            if previous == Some(item.version.as_str()) {
                continue;
            }
            if previous.is_some() {
                updated.push(item.identity.clone());
                if item.applies_to.is_none() {
                    items.push(tau_proto::DiscoveryContextItem {
                        content: String::new(),
                        ..item.clone()
                    });
                    continue;
                }
            }
            items.push(item.clone());
        }
        if items.is_empty() && workdirs.is_empty() {
            return None;
        }
        Some(tau_proto::DiscoveryContextDelivery {
            notice_only: !updated.is_empty(),
            workdirs,
            scope,
            items,
            updated,
        })
    }

    fn workdirs_for_inference(
        &self,
        cid: &AgentId,
        agent: &Agent,
    ) -> Vec<tau_proto::ShellWorkdirContext> {
        let Some(id) = agent.identity.agent_id.as_ref() else {
            return Vec::new();
        };
        let store = &self.prompt_coordination.context_discovery.agent_context;
        if !store.has_workdirs(id) || Self::agent_uses_non_tool_prompt_surface(agent) {
            return Vec::new();
        }
        let role = self.role_name_for_agent(agent);
        let Ok(owner) = self.select_inference_dispatch(cid, None) else {
            return Vec::new();
        };
        let specs = self.gather_effective_tool_specs_for_role_model(&role, Some(&owner.model));
        self.visible_shell_workdirs(id, &specs)
    }

    /// Match correlated cwd declarations to the capability surface of this
    /// agent.
    pub(super) fn visible_shell_workdirs(
        &self,
        id: &tau_proto::AgentId,
        specs: &[tau_proto::ToolSpec],
    ) -> Vec<tau_proto::ShellWorkdirContext> {
        let store = &self.prompt_coordination.context_discovery.agent_context;
        let mut workdirs = Vec::new();
        for spec in specs {
            if !spec.tags.iter().any(|t| t.as_str() == "shell:workdir")
                || !self.tool_identity_is_authorized(&spec.name, Some(id))
            {
                continue;
            }
            if let Some(provider) = self
                .tool_routing
                .registry
                .resolve_provider(spec.name.as_str())
                && let Some(workdir) = store.workdir(
                    id,
                    &provider.connection_id,
                    self.tool_model_visible_name(spec),
                )
            {
                workdirs.push(workdir);
            }
        }
        workdirs.sort_by(|a, b| a.publisher.cmp(&b.publisher));
        workdirs
    }

    /// Only a writable checkpoint can accept new chronological items.
    pub(super) fn writable_discovery_delta(
        &self,
        cid: &AgentId,
    ) -> Option<tau_proto::DiscoveryContextDelivery> {
        if self.discovery_checkpoint_is_protected(cid) {
            return None;
        }
        self.discovery_context_delta(cid)
    }

    /// Neither refreshing nor appending new guidance may delay or rebuild a
    /// checkpoint retry or a successor with a captured through cut.
    pub(super) fn discovery_checkpoint_is_protected(&self, cid: &AgentId) -> bool {
        self.runtime_io
            .publication
            .capacity_rejected_activations
            .contains_key(cid)
            || self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| {
                    !matches!(
                        agent.dispatch.activation_dispatch,
                        path_crate_agent::ActivationDispatchState::None
                    ) || matches!(
                        agent.turn.output_length_continuation,
                        path_crate_agent::OutputLengthContinuationState::OwnerReady(_)
                    )
                })
    }

    /// Append passive guidance immediately before an already-authorized
    /// inference. The existing activation remains its sole wake and dispatch
    /// owner.
    pub(super) fn deliver_discovery_for_activation(&mut self, cid: &AgentId) -> bool {
        let Some(delivery) = self.writable_discovery_delta(cid) else {
            return false;
        };
        let Some(agent_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.clone())
        else {
            return false;
        };
        self.publish_for_agent(
            cid,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                agent_id,
                inference_activation: false,
                text: String::new(),
                discovery_context: Some(delivery),
                message_class: tau_proto::PromptMessageClass::Internal,
            }),
        );
        true
    }
}
