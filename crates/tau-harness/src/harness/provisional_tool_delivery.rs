//! Seal ordinary provisional tools only when a whole native round can close.

use super::*;
use crate::agent::DeliveryDeadlineKind;
use crate::tool_turn::ProvisionalToolRound;

impl Harness {
    /// Inspect provisional eligibility without granting inference authority.
    /// Native-only siblings, accepted terminals and special publication owners
    /// retain their existing barriers; ordinary dispatch still requires Idle.
    pub(super) fn provisional_tool_round(&self, cid: &AgentId) -> Option<ProvisionalToolRound> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        if agent.dispatch.terminating
            || agent.dispatch.pending_cancel.is_some()
            || agent.dispatch.in_flight_prompt.is_some()
            || !matches!(agent.turn.turn_state, AgentTurnState::ToolsRunning { .. })
            || !matches!(
                agent.dispatch.activation_dispatch,
                crate::agent::ActivationDispatchState::None
            )
            || self.has_deferred_prompt_dispatch_for(cid)
        {
            return None;
        }
        let mut round = self
            .tool_routing
            .tool_runtime
            .tool_turn
            .provisional_round_for(cid)?;
        let AgentTurnState::ToolsRunning { remaining_calls } = &agent.turn.turn_state else {
            return None;
        };
        let remaining = remaining_calls.ordered_remaining();
        let candidates: HashSet<_> = round.calls.iter().collect();
        if remaining.len() != candidates.len()
            || remaining.iter().any(|call| !candidates.contains(call))
            || round.calls.iter().any(|call| {
                self.tool_routing
                    .tool_runtime
                    .pending_terminal_observations
                    .contains_key(call)
                    || self
                        .tool_routing
                        .tool_runtime
                        .retained_terminals
                        .contains_key(call)
                    || self.tool_routing.tool_runtime.images.contains(call)
            })
        {
            return None;
        }
        round.calls = remaining;
        Some(round)
    }

    /// Select notification advice for a prospective continuation, not dispatch.
    pub(super) fn provisional_notification_kind(&self, cid: &AgentId) -> DeliveryDeadlineKind {
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| {
                agent.turn.work_status.phase() == tau_proto::AgentWorkStatusPhase::Waiting
            })
        {
            DeliveryDeadlineKind::WaitAny
        } else {
            DeliveryDeadlineKind::Idle
        }
    }

    /// Reuse branch, passive-input and wait-mask rules for early sealing.
    fn provisional_has_ready_input(&self, cid: &AgentId) -> bool {
        self.pending_wait_preemption_at(
            cid,
            &HashSet::new(),
            self.provisional_notification_kind(cid),
            false,
            Instant::now(),
        )
        .is_some()
    }

    /// A ready input can select the eligibility cut; otherwise the oldest
    /// dispatch-anchored fallback selects it. Blocked rounds own no ticking
    /// timer, and a later terminal/owner transition rechecks their overdue cut.
    pub(super) fn next_provisional_background_deadline(&self) -> Option<Instant> {
        self.agent_runtime
            .agent_registry
            .agents
            .keys()
            .filter_map(|cid| {
                let round = self.provisional_tool_round(cid)?;
                Some(if self.provisional_has_ready_input(cid) {
                    round.eligible_at
                } else {
                    round.eligible_at.max(round.fallback_at)
                })
            })
            .min()
    }

    /// Reserve eligible unfinished calls at the irreversible lane-selection
    /// cut, then publish each ordinary placeholder independently. Reserving the
    /// cohort before publication prevents synchronous continuations from
    /// selecting the same call twice; it is not an atomic journal operation.
    pub(super) fn seal_provisional_tool_rounds_at(&mut self, now: Instant) {
        let calls: Vec<_> = self
            .agent_runtime
            .agent_registry
            .agents
            .keys()
            .filter_map(|cid| {
                let round = self.provisional_tool_round(cid)?;
                (round.eligible_at <= now
                    && (round.fallback_at <= now || self.provisional_has_ready_input(cid)))
                .then_some(round.calls)
            })
            .flatten()
            .collect();
        let reserved: Vec<_> = calls
            .into_iter()
            .filter(|call| {
                self.tool_routing
                    .tool_runtime
                    .tool_turn
                    .begin_backgrounding(call)
            })
            .collect();
        for call in reserved {
            self.observe_tool_backgrounded(&call);
            self.publish_synthetic_background_result(&call);
        }
    }
}
