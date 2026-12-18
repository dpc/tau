//! Transfer a recovered writer only when the requesting runtime commits
//! membership.

use super::*;
use crate::harness::history_lifecycle::HistoryLoad;
use crate::harness::start_coordinator::StartPhase;

/// One publication authority, shared only across the prefetch-to-publication
/// cut. The FIFO holds a weak reference, so any discard wakes its failure path.
#[derive(Debug)]
pub(in crate::harness) struct ReloadTicket {
    /// Interception cannot change the identity or semantics of this load.
    pub(in crate::harness) loaded: tau_proto::SessionAgentLoaded,
    /// Wake the scheduler on drop, including cancellation during interception.
    tx: mpsc::Sender<HarnessEvent>,
}

impl Drop for ReloadTicket {
    fn drop(&mut self) {
        let _ = self.tx.send(HarnessEvent::Command(
            HarnessCommand::RetiredAgentStorageProgress,
        ));
    }
}

impl Harness {
    pub(super) fn begin_retired_reload(
        &mut self,
        id: &AgentId,
        start: Option<tau_proto::StartOperationId>,
    ) {
        let loaded = tau_proto::SessionAgentLoaded {
            main: self.is_main_agent_load(id),
            session_id: self.session_runtime.current_session_id.clone(),
            agent_id: id.clone(),
            agent_initialization_id: self.mint_agent_initialization_id(),
            ephemeral: false,
        };
        let ticket = Arc::new(ReloadTicket {
            loaded: loaded.clone(),
            tx: self.runtime_io.tx.clone(),
        });
        self.session_runtime
            .retired_storage
            .slots
            .get_mut(id)
            .expect("selected")
            .handoff = Some((
            loaded.agent_initialization_id.clone(),
            Arc::downgrade(&ticket),
        ));
        self.begin_history_load(&loaded);
        self.publish_or_prefetch_history_load(HistoryLoad {
            loaded,
            start_id: start,
            persist: true,
            reload: Some(ticket),
        });
    }

    /// Validate the same load, session, runtime, and writer immediately before
    /// admission.
    pub(in crate::harness) fn reload_may_commit(
        &self,
        ticket: &ReloadTicket,
        loaded: &tau_proto::SessionAgentLoaded,
    ) -> bool {
        let id = &loaded.agent_id;
        let Some(slot) = self.session_runtime.retired_storage.slots.get(id) else {
            return false;
        };
        loaded == &ticket.loaded
            && slot.phase == Phase::Transient
            && slot
                .handoff
                .as_ref()
                .is_some_and(|(_, pending)| std::ptr::eq(pending.as_ptr(), ticket))
            && self
                .session_runtime
                .agent_store
                .managed_persistence_lease(id)
                .is_some_and(|lease| {
                    slot.lease
                        .as_ref()
                        .is_some_and(|prior| lease.is_same_generation_as(prior))
                })
            && matches!(slot.pending.front(), Some((_, Demand::Load(load))) if self.reload_is_current(id, load))
    }

    /// Transfer the exact writer at successful semantic admission, before load
    /// reactions.
    pub(in crate::harness) fn adopt_committed_reload(&mut self, ticket: &ReloadTicket) {
        let id = &ticket.loaded.agent_id;
        let Some(Demand::Load(load)) = self.pop_retired_demand(id) else {
            unreachable!("validated load head")
        };
        let slot = self
            .session_runtime
            .retired_storage
            .slots
            .get_mut(id)
            .expect("validated");
        slot.handoff = None;
        slot.phase = Phase::Adopted;
        slot.retired_here = true;
        if let Some((operator, runtime)) = load.operator {
            self.session_runtime.retired_storage.discovering.insert(
                id.clone(),
                (ticket.loaded.agent_initialization_id.clone(), operator),
            );
            self.agent_runtime
                .agent_registry
                .agents
                .insert(id.clone(), *runtime);
            self.restore_agent_context_usage(id, id);
        }
        // Unload discarded the old context bucket, including the harness's
        // own role catalog. Rebuild it before discovery can resume prompts.
        self.publish_delegate_roles_context();
        self.install_load_discovery(id, &ticket.loaded.agent_initialization_id);
        self.seed_agent_creator_topology(id);
        self.install_ready_agent_runtime(&load.cid, id, load.metadata, false);
    }

    pub(super) fn reject_retired_reload(&mut self, id: &AgentId, load: Reload, reason: &str) {
        if let Some((operator, _)) = load.operator {
            operator.reply(self, LoadOutcome::TransitionRejected);
            return;
        }
        // Membership was never installed. Remove only this provisional runtime;
        // an older terminal must not tear down its replacement or publish
        // unload.
        if self.reload_runtime_matches(id, &load)
            && self.agent_runtime.agent_registry.agent_routes.get(id) != Some(&load.cid)
        {
            self.fail_pending_initial_prompts(
                &load.cid,
                tau_proto::AgentPromptFailureStage::Preprocessing,
                reason,
            );
            self.cancel_agent_synchronized_publications(&load.cid);
            self.agent_runtime.agent_registry.agents.remove(&load.cid);
        }
        if let Some(start_id) = load.start {
            self.reject_start_phase(
                StartPhaseOwner {
                    start_id,
                    expected_phase: StartPhase::AwaitLoadedCommit,
                    expected_event: tau_proto::EventName::SESSION_AGENT_LOADED,
                },
                tau_proto::AgentStartFailure::StorageAdmission,
            );
        }
    }

    pub(super) fn reload_is_current(&self, id: &AgentId, load: &Reload) -> bool {
        if let Some((operator, runtime)) = &load.operator {
            return self.operator_load_current(operator)
                && &operator.request.agent_id == id
                && runtime.identity.runtime_incarnation == load.incarnation;
        }
        self.reload_runtime_matches(id, load)
            && load.start.is_none_or(|start| {
                self.agent_runtime
                    .agent_registry
                    .start_coordinator
                    .operations
                    .get(&start)
                    .is_some_and(|op| op.phase == StartPhase::AwaitLoadedCommit)
            })
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(&load.cid)
                .is_some_and(|a| !a.dispatch.terminating)
    }

    fn reload_runtime_matches(&self, id: &AgentId, load: &Reload) -> bool {
        load.session == self.session_runtime.current_session_generation
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(&load.cid)
                .is_some_and(|agent| {
                    agent.identity.runtime_incarnation == load.incarnation
                        && agent.identity.agent_id.as_ref() == Some(id)
                })
    }

    pub(in crate::harness) fn defer_retired_load(
        &mut self,
        cid: &AgentId,
        id: &AgentId,
        metadata: Vec<tau_proto::AgentInitialMetadata>,
        start: Option<tau_proto::StartOperationId>,
    ) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        let incarnation = agent.identity.runtime_incarnation;
        let start = start.or(agent.identity.start_operation_id);
        if let Some(start_id) = start
            && let Some(op) = self
                .agent_runtime
                .agent_registry
                .start_coordinator
                .operations
                .get_mut(&start_id)
        {
            op.retired_reload = true;
        }
        if self.session_runtime.retired_storage.slots[id]
            .pending
            .iter()
            .any(|(_, d)| matches!(d, Demand::Load(load) if load.incarnation == incarnation && (start.is_none() || load.start == start)))
        {
            return;
        }
        let load = Reload {
            operator: None,
            cid: cid.clone(),
            incarnation,
            session: self.session_runtime.current_session_generation,
            metadata,
            start,
        };
        let bytes = tau_proto::encode_message_to_vec(&(&load.cid, &load.metadata, load.start))
            .map_or(usize::MAX, |encoded| encoded.len());
        self.queue_retired_demand(id.clone(), bytes, Demand::Load(load));
    }
}
