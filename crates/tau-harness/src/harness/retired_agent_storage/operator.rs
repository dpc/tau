//! Explicit, same-session revival. This is not a startup recovery driver:
//! without proof of an idle detached delegate, leave membership unchanged.
use super::*;
use crate::harness::bridge_receiver::BRIDGE_RECEIVER_AGENT_METADATA_KEY;

pub(super) struct OperatorLoad {
    requester: tau_proto::ConnectionId,
    pub(super) request: tau_proto::LoadSessionAgent,
    pub(super) session: SessionGeneration,
}

impl OperatorLoad {
    pub(super) fn reply(self, h: &mut Harness, outcome: LoadOutcome) {
        let _ = h.runtime_io.bus.send_to(
            &self.requester,
            None,
            HarnessOutputMessage::LoadSessionAgentResult(tau_proto::LoadSessionAgentResult {
                request: self.request,
                outcome,
            }),
        );
    }
}

impl Harness {
    pub(in crate::harness) fn handle_load_session_agent(
        &mut self,
        client: &tau_proto::ConnectionId,
        request: tau_proto::LoadSessionAgent,
    ) {
        let operator = OperatorLoad {
            requester: client.clone(),
            request,
            session: self.session_runtime.current_session_generation,
        };
        let id = &operator.request.agent_id;
        let registry = &self.agent_runtime.agent_registry;
        let storage = &self.session_runtime.retired_storage;
        let outcome = if operator.request.session_id != self.session_runtime.current_session_id {
            LoadOutcome::StaleSession
        } else if !self.can_load_member() {
            LoadOutcome::MembershipUnavailable
        } else if !registry.roster_ever_loaded.contains(id) {
            LoadOutcome::AgentNotFound
        } else if self.is_main_agent_load(id) || !registry.roster_durable_ever_loaded.contains(id) {
            LoadOutcome::UnsupportedAgent
        } else if registry.pending_operator_unloads.contains_key(id)
            || storage.discovering.contains_key(id)
            || self
                .prompt_coordination
                .context_discovery
                .pending_agents
                .contains_key(id)
            || storage.slots.get(id).is_some_and(|slot| {
                slot.pending
                    .iter()
                    .any(|(_, d)| matches!(d, Demand::Load(_) | Demand::Operator(_)))
            })
        {
            LoadOutcome::Busy
        } else if registry.roster_loaded.contains(id) {
            if registry
                .agent_routes
                .get(id)
                .and_then(|cid| registry.agents.get(cid))
                .is_some_and(|agent| !agent.dispatch.terminating)
                && self
                    .prompt_coordination
                    .context_discovery
                    .initialized_agent_context
                    .contains_key(id)
            {
                LoadOutcome::AlreadyLoaded
            } else {
                LoadOutcome::AgentUnavailable
            }
        } else if !self.operator_load_current(&operator) {
            LoadOutcome::Busy
        } else {
            let bytes = tau_proto::encode_message_to_vec(&operator.request)
                .map_or(usize::MAX, |encoded| encoded.len());
            self.session_runtime
                .retired_storage
                .slots
                .entry(id.clone())
                .or_insert_with(|| Slot {
                    phase: Phase::Cold,
                    lease: None,
                    creation: None,
                    retired_here: false,
                    pending: VecDeque::new(),
                    handoff: None,
                });
            self.queue_retired_demand(id.clone(), bytes, Demand::Operator(operator));
            return;
        };
        operator.reply(self, outcome);
    }

    fn can_load_member(&self) -> bool {
        !self.ui_runtime.shutdown_requested
            && !self.session_runtime.shutdown_published
            && self.agent_runtime.agent_registry.roster_valid
            && !self.session_runtime.storage_mode.is_ephemeral()
    }

    pub(super) fn operator_load_current(&self, operator: &OperatorLoad) -> bool {
        let id = &operator.request.agent_id;
        let registry = &self.agent_runtime.agent_registry;
        operator.session == self.session_runtime.current_session_generation
            && operator.request.session_id == self.session_runtime.current_session_id
            && self.can_load_member()
            && !self.is_main_agent_load(id)
            && registry.roster_durable_ever_loaded.contains(id)
            && !registry.roster_loaded.contains(id)
            && !registry.session_loaded.contains(id)
            && !registry.agent_routes.contains_key(id)
            && !registry.agents.contains_key(id)
            && !registry.pending_operator_unloads.contains_key(id)
    }

    pub(super) fn prepare_operator_runtime(&mut self, id: &AgentId) -> Result<Agent, LoadOutcome> {
        let role = self.validate_saved_delegate(id)?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(id.as_str())
            .expect("validated");
        let head = tree.head();
        let display_name = tree.display_name().map(str::to_owned);
        let incarnation = self.mint_agent_runtime_incarnation();
        let mut agent = Agent::new(
            id.clone(),
            incarnation,
            self.session_runtime.current_session_id.clone(),
            tau_proto::PromptOriginator::User,
            head,
            None,
        );
        agent.identity.agent_id = Some(id.clone());
        agent.identity.role = Some(role);
        agent.identity.display_name = display_name;
        agent.turn.finished_normally = true;
        Ok(agent)
    }

    /// Shared with idle retirement: never deliberately strand a delegate
    /// whose current journal could not be explicitly loaded.
    pub(in crate::harness) fn validate_saved_delegate(
        &self,
        id: &AgentId,
    ) -> Result<String, LoadOutcome> {
        let store = &self.session_runtime.agent_store;
        let tree = store
            .agent(id.as_str())
            .ok_or(LoadOutcome::StorageUnavailable)?;
        let records = store
            .agent_event_history(id.as_str())
            .map_err(|_| LoadOutcome::StorageUnavailable)?;
        let Some(Event::AgentStarted(start)) = records.first().map(|record| &record.event) else {
            return Err(LoadOutcome::UnsupportedAgent);
        };
        if start.parent_agent.is_none()
            || start.ephemeral
            || !matches!(
                start.creator,
                Some(
                    tau_proto::AgentCreator::Agent { .. }
                        | tau_proto::AgentCreator::Extension { .. }
                )
            )
            || [
                path_crate_harness::subagents_tool::PEER_ENTRYPOINT_AGENT_METADATA_KEY,
                BRIDGE_RECEIVER_AGENT_METADATA_KEY,
            ]
            .iter()
            .any(|key| {
                tree.metadata()
                    .get(&tau_proto::AgentMetadataKey::new(*key))
                    .is_some_and(|v| v.value == CborValue::Bool(true))
            })
        {
            return Err(LoadOutcome::UnsupportedAgent);
        }
        let restored = self.restored_agent_runtime_from_log(id.as_str());
        let role = restored.role.ok_or(LoadOutcome::RoleUnavailable)?;
        if !restored.resumable
            || !restored.originator.is_user()
            || restored.navigation_mode != tau_proto::AgentNavigationMode::ActiveAuto
            || !Self::settled_worker_history(tree, &records)
            || !self.derive_replay_message_wakes(id.as_str()).is_empty()
            || !self
                .derive_replay_prompt_activations(id.as_str())
                .is_empty()
        {
            return Err(LoadOutcome::Unsettled);
        }
        Ok(role)
    }

    /// Startup's ordinary-worker classification also covers user adoption and
    /// certain failure paths. Neither is sufficient proof for retirement.
    pub(in crate::harness) fn settled_worker_history(
        tree: &tau_core::AgentTree,
        records: &[tau_core::PersistedAgentEvent],
    ) -> bool {
        let Some((seq, response)) = records.iter().rev().find_map(|record| match &record.event {
            Event::ProviderResponseFinished(response) => Some((record.seq, response)),
            _ => None,
        }) else {
            return false;
        };
        // A cancellation or a pending retry can close the checkpoint without
        // a response. An earlier turn's EndTurn cannot settle that dispatch.
        let latest_dispatch = records.iter().rev().find_map(|record| match &record.event {
            Event::AgentInferenceDispatchStarted(start) if start.operation.is_inference() => {
                Some((record.seq, &start.agent_prompt_id))
            }
            _ => None,
        });
        if !latest_dispatch.is_some_and(|(start, prompt)| {
            start.get() < seq.get() && prompt == &response.agent_prompt_id
        }) {
            return false;
        }
        let Some(node) = tree.assistant_response_node_for_durable_event_seq(seq) else {
            return false;
        };
        tree.is_ancestor_head(
            tau_proto::AgentHead::Node(node),
            tree.head()
                .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
        ) && response.stop_reason == tau_proto::ProviderStopReason::EndTurn
            && response.error.is_none()
            && response.failure_kind.is_none()
            && !response.interrupted_retry
            && response.final_status_disposition == tau_proto::FinalStatusDisposition::Accepted
            && response.recovery_disposition == tau_proto::ContextRecoveryDisposition::None
            && !response
                .output_items
                .iter()
                .any(|item| matches!(item, ContextItem::ToolCall(_)))
            && !records
                .iter()
                .any(|record| idle_delegate::human_adoption(&record.event))
            && matches!(
                tree.inference_dispatch_recovery(),
                Some(tau_core::InferenceDispatchRecovery::CompletedThrough(_))
            )
            && tree.pending_interrupted_inference().is_none()
            && tree.standalone_compaction_recovery().is_none()
            && tree.manual_compaction_recoveries().is_empty()
            && tree.response_continuation_outer_turn().is_none()
            && tree.output_length_continuation_recovery().is_none()
            && tree.output_length_terminal_incomplete().is_none()
            && tree.output_length_dormant_repair().is_none()
            && tree.unresolved_foreground_tool_calls().is_empty()
            && tree
                .unresolved_background_tool_calls_from(tree.head(), records)
                .is_empty()
    }

    pub(in crate::harness) fn complete_operator_load(
        &mut self,
        context: &tau_proto::AgentInitializationContextSet,
    ) {
        let discovering = &mut self.session_runtime.retired_storage.discovering;
        if discovering
            .get(&context.agent_id)
            .is_some_and(|(init, _)| init == &context.agent_initialization_id)
        {
            let (_, operator) = discovering.remove(&context.agent_id).expect("matched");
            operator.reply(self, LoadOutcome::Loaded);
        }
    }

    /// A stale revision or retryable capacity failure cannot settle this load.
    pub(in crate::harness) fn reject_operator_discovery(
        &mut self,
        context: &tau_proto::AgentInitializationContextSet,
        message: &str,
    ) {
        let id = &context.agent_id;
        if self
            .session_runtime
            .retired_storage
            .discovering
            .get(id)
            .is_some_and(|(init, _)| init == &context.agent_initialization_id)
            && self
                .prompt_coordination
                .context_discovery
                .pending_agents
                .get(id)
                .is_some_and(|pending| {
                    pending.initialization_id == context.agent_initialization_id
                        && pending.revision == context.discovery_revision
                })
        {
            self.fail_agent_initialization(id, message);
        }
    }

    /// Keep the committed membership and writer, just like an unavailable
    /// cold restore. Reuse normal teardown to settle parked prompts and
    /// watches.
    pub(in crate::harness) fn fail_operator_load(
        &mut self,
        id: &AgentId,
        cid: &AgentId,
        message: &str,
    ) -> bool {
        if !self
            .session_runtime
            .retired_storage
            .discovering
            .contains_key(id)
        {
            return false;
        }
        let registry = &mut self.agent_runtime.agent_registry;
        let role = registry.agents[cid]
            .identity
            .role
            .clone()
            .expect("validated role");
        registry.restored_unavailable.insert(id.clone(), role);
        self.emit_info_important(&format!("loaded agent `{id}` is unavailable: {message}"));
        self.remove_agent_expected(cid);
        true
    }

    pub(in crate::harness) fn finish_failed_operator_load(&mut self, id: &AgentId) {
        if let Some((_, operator)) = self.session_runtime.retired_storage.discovering.remove(id) {
            operator.reply(self, LoadOutcome::DiscoveryFailed);
        }
    }
}
