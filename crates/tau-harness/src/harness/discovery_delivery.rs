//! Discovery user messages join existing inference, never creating activation.

use std::collections::BTreeMap;

use super::*;

/// Track latest instruction bodies that the model can reconstruct from the
/// retained window. A diff is usable only if its exact base is already there.
fn visible_instruction_bodies<'a>(
    receipts: &[&'a tau_proto::DiscoveryContextDelivery],
) -> HashMap<&'a str, &'a tau_proto::DiscoveryContextItem> {
    let mut visible: HashMap<&str, &tau_proto::DiscoveryContextItem> = HashMap::new();
    for receipt in receipts {
        for item in receipt
            .items
            .iter()
            .filter(|i| i.identity.starts_with("agents:"))
        {
            let key = item.identity.as_str();
            let diff = receipt
                .instruction_diffs
                .as_ref()
                .and_then(|diffs| diffs.get(key));
            let available = match diff {
                Some(diff) => visible.get(key).is_some_and(|base| {
                    base.version == diff.base_version && same_instruction_scope(base, item)
                }),
                None => !receipt.is_legacy_instruction_marker(item),
            };
            if available {
                visible.insert(key, item);
            } else {
                visible.remove(key);
            }
        }
    }
    visible
}

fn same_instruction_scope(
    left: &tau_proto::DiscoveryContextItem,
    right: &tau_proto::DiscoveryContextItem,
) -> bool {
    left.authority == right.authority && left.applies_to == right.applies_to
}

/// Scoped instructions hide their source paths, so the target directory must
/// identify a single document before its envelope can carry a diff.
fn instruction_target_is_unique(
    item: &tau_proto::DiscoveryContextItem,
    current: &[tau_proto::DiscoveryContextItem],
    receipts: &[&tau_proto::DiscoveryContextDelivery],
) -> bool {
    item.applies_to.is_none()
        || receipts
            .iter()
            .flat_map(|receipt| &receipt.items)
            .chain(current)
            .all(|other| other.applies_to != item.applies_to || other.identity == item.identity)
}

impl Harness {
    /// Deduplicate skill advertisements per agent, and instructions and
    /// workdirs within the selected context.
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
        let mut instruction_diffs = None;
        let announced = tree.announced_discovery_versions();
        let visible_instructions = visible_instruction_bodies(&receipts);
        for item in current {
            let key = item.identity.as_str();
            let previous = announced.get(key).map(String::as_str);
            if !key.starts_with("agents:") {
                if previous == Some(item.version.as_str()) {
                    continue;
                }
                let mut advertisement = item.clone();
                if previous.is_some() {
                    updated.push(item.identity.clone());
                    advertisement.content.clear();
                }
                items.push(advertisement);
                continue;
            }

            // Another branch can have announced a different version. Only
            // the selected context tells us what the model can already see.
            let visible = visible_instructions.get(key).copied();
            let same_scope = visible.filter(|base| same_instruction_scope(base, item));
            if same_scope.is_some_and(|base| base.version == item.version) {
                continue;
            }
            if visible.is_some() || previous.is_some_and(|version| version != item.version) {
                updated.push(item.identity.clone());
                // Even a full update can carry an empty body, unlike a legacy
                // bodyless update marker.
                let diffs = instruction_diffs.get_or_insert_with(BTreeMap::new);
                if let Some(diff) = same_scope
                    .filter(|_| instruction_target_is_unique(item, current, &receipts))
                    .and_then(|base| {
                        tau_proto::DiscoveryInstructionDiff::shorter_than_replacement(base, item)
                    })
                {
                    diffs.insert(item.identity.clone(), diff);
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
            instruction_diffs,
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
