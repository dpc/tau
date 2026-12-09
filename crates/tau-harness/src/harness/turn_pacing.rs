//! Minimum response-to-request interval, scoped to a live agent incarnation.

use super::*;

impl Harness {
    /// Start once for an owned provider terminal, before it can schedule its
    /// successor.
    pub(super) fn start_turn_floor(&mut self, cid: &AgentId, prompt: &AgentPromptId) {
        let floor = self
            .config
            .accepted_harness_settings
            .agent_timing
            .min_turn_time;
        if !floor.is_zero()
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && agent
                .dispatch
                .last_provider_dispatch
                .as_mut()
                .is_some_and(|last| last.complete(prompt))
        {
            agent.dispatch.turn_not_before = Some(Instant::now() + floor);
        }
    }

    /// Only the deadline handler releases the gate, after folding eligible
    /// inputs.
    pub(super) fn turn_is_paced(&self, cid: &AgentId) -> bool {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.dispatch.turn_not_before.is_some())
    }

    /// Earliest live-agent pacing deadline.
    pub(super) fn next_turn_floor(&self) -> Option<Instant> {
        if self.runtime_io.turn_floor_release.is_some() {
            return None;
        }
        self.agent_runtime
            .agent_registry
            .agents
            .values()
            .filter_map(|agent| agent.dispatch.turn_not_before)
            .min()
    }

    /// Put a fixed cut behind input already in the FIFO (or held for deadline
    /// catch-up). Later ingress cannot starve it. Other deadline classes keep
    /// their usual precedence over the buffered event.
    pub(super) fn queue_turn_floor_release(&mut self, cut: Instant) {
        self.runtime_io.turn_floor_release = Some(cut);
        if !self.runtime_io.component_ingress.fence_turn_release(cut) {
            self.post_turn_floor_release(cut);
        }
    }

    /// Enqueue the marker once any pre-cut occupied ingress slot has
    /// transferred.
    pub(super) fn post_turn_floor_release(&self, cut: Instant) {
        self.runtime_io
            .tx
            .send(HarnessEvent::Command(HarnessCommand::ReleaseTurnFloors(
                cut,
            )))
            .expect("live runtime owns its receiver");
    }

    /// Resume the ordinary scheduler or the exact checkpoint parked by a
    /// fixed-cut operation.
    pub(super) fn release_turn_floors(&mut self, now: Instant) {
        if self.runtime_io.turn_floor_release != Some(now) {
            return;
        }
        self.runtime_io.turn_floor_release = None;
        let due: Vec<_> = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .filter(|(_, agent)| {
                agent
                    .dispatch
                    .turn_not_before
                    .is_some_and(|deadline| deadline <= now)
            })
            .map(|(cid, _)| cid.clone())
            .collect();
        for cid in due {
            // A continuation can already own a wake. Fold through its normal
            // publication path while checkpoint selection is still held,
            // including passive arrivals.
            if self.has_deferred_prompt_dispatch_for(&cid)
                && self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .is_some_and(|agent| {
                        matches!(
                            agent.dispatch.activation_dispatch,
                            path_crate_agent::ActivationDispatchState::None
                        ) && !agent.dispatch.pending_prompts.is_empty()
                    })
            {
                self.fold_pending_prompts_as_steered(&cid);
            }
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.dispatch.turn_not_before = None;
                if let Some(id) = agent.identity.agent_id.clone() {
                    self.resume_parked_materialization(&id);
                }
            }
            if let Some(retry) = self
                .prompt_coordination
                .provider_admission
                .retries
                .get_mut(&cid)
                && std::mem::take(&mut retry.waiting_for_turn_floor)
            {
                let cut = retry
                    .checkpoint
                    .as_ref()
                    .map(|checkpoint| checkpoint.activation_cut);
                self.checkpoint_or_send_prompt(&cid, cut);
            }
        }
        self.drain_publish_idle_dispatches();
        self.try_advance_queue();
    }
}
