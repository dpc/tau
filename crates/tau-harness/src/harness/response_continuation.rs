//! Canonical response and closed-tool continuation using ordinary dispatch.

use super::*;

/// Maximum additional samplings authorized by explicit no-tool responses in
/// one outer turn. Durable selected-branch terminals supply the counter.
const RESPONSE_CONTINUATION_LIMIT: usize = 16;

/// Preserve the established cut policy while sharing source and branch
/// authority.
enum ContinuationCut {
    SourceCheckpoint,
    LiveToolBoundary,
}

impl Harness {
    /// Enforce the finite response-continuation budget before terminal shaping
    /// and accounting. Accepted output and paid usage remain intact on
    /// exhaustion.
    pub(super) fn normalize_response_continuation(
        &self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        has_tool_calls: bool,
    ) {
        if response.stop_reason != ProviderStopReason::Continue {
            return;
        }
        if response.error.is_some() || response.failure_kind.is_some() {
            response.stop_reason = ProviderStopReason::Error;
        } else if has_tool_calls {
            response.stop_reason = ProviderStopReason::ToolCalls;
        } else if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|id| self.session_runtime.agent_store.agent(id))
            .is_some_and(|tree| tree.response_continuation_count() >= RESPONSE_CONTINUATION_LIMIT)
        {
            response.stop_reason = ProviderStopReason::Error;
            response.error = Some("Provider response continuation limit reached (16 additional samplings per outer turn).".to_owned());
            response.failure_kind = Some(tau_proto::ProviderFailureKind::RequestRejected);
        }
    }

    /// Continue only from a committed selected response or closed tool round.
    /// Reuse the ordinary preflight/compaction/checkpoint pipeline without
    /// inventing an input.
    pub(super) fn continue_after_committed_response(&mut self, cid: &AgentId) {
        let Some((work, turn)) = self.selected_continuation(cid, ContinuationCut::SourceCheckpoint)
        else {
            return;
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::Active(turn);
            // An inner-round boundary, not the outer-turn Idle transition.
            agent.turn.turn_state = AgentTurnState::Idle;
            agent.turn.terminal_notice_eligible = false;
        }
        self.enqueue_activation_dispatch(cid.clone(), work);
        self.drain_publish_idle_dispatches();
    }

    /// Install canonical last-tool debt after the existing wait, repair and
    /// steer gates.
    pub(super) fn dispatch_after_tool_boundary(&mut self, cid: &AgentId) {
        let Some((work, _)) = self.selected_continuation(cid, ContinuationCut::LiveToolBoundary)
        else {
            // Synthetic and canceled rounds have distinct live completion
            // policy.
            self.dispatch_activation_after_publish_idle(cid);
            return;
        };
        self.enqueue_activation_dispatch(cid.clone(), work);
        self.drain_publish_idle_dispatches();
    }

    fn selected_continuation(
        &self,
        cid: &AgentId,
        policy: ContinuationCut,
    ) -> Option<(
        interception::DeferredActivationObligation,
        tau_proto::AgentOuterTurnId,
    )> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(agent.identity.agent_id.as_deref()?)?;
        let (source, boundary) = tree.pending_inference_boundary()?;
        let turn = tree
            .prompt_started(&source.agent_prompt_id)?
            .outer_turn_id
            .clone()?;
        let cut = match policy {
            ContinuationCut::SourceCheckpoint => Some(source.activation_cut),
            ContinuationCut::LiveToolBoundary => self.activation_cut_before_current_head(cid),
        };
        Some((
            interception::DeferredActivationObligation::Continuation {
                prompt: source.agent_prompt_id.clone(),
                boundary,
                cut,
            },
            turn,
        ))
    }

    /// Whether an unclaimed response or closed tool round owns cancellable
    /// work.
    pub(super) fn has_pending_response_continuation(&self, cid: &AgentId) -> bool {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|id| self.session_runtime.agent_store.agent(id))
            .and_then(tau_core::AgentTree::pending_inference_continuation)
            .is_some()
    }

    /// A queued continuation survives rejected admission, but a committed
    /// checkpoint or standalone start acknowledges covered entries. Finish
    /// on departure from either an explicit response or its tool aggregate,
    /// just as when navigation precedes the last result. Reselecting the
    /// branch must not revive a finished turn.
    pub(super) fn retire_abandoned_response_continuation(&mut self, cid: &AgentId) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        let path_crate_agent::OuterTurnRuntimeState::Active(turn) = &agent.turn.outer_turn else {
            return;
        };
        if !matches!(agent.turn.turn_state, AgentTurnState::Idle)
            || !matches!(
                agent.dispatch.activation_dispatch,
                path_crate_agent::ActivationDispatchState::None
            )
            || agent.dispatch.in_flight_prompt.is_some()
        {
            return;
        }
        let queue = &self.runtime_io.publication.idle_dispatches;
        let Some(index) = queue.iter().position(|entry| {
            let interception::DeferredActivationObligation::Continuation {
                prompt,
                boundary: tau_proto::AgentHead::Node(node),
                ..
            } = &entry.obligation
            else {
                return false;
            };
            &entry.cid == cid
                && self.owner_node_is_off_branch(cid, |tree| {
                    (tree.prompt_started(prompt)?.outer_turn_id.as_ref() == Some(turn)
                        && (tree.provider_prompt_for_response_node(*node).as_ref() == Some(prompt)
                            || tree.owns_unclaimed_tool_round(prompt, *node)))
                    .then_some(*node)
                })
        }) else {
            return;
        };
        self.runtime_io.publication.idle_dispatches.remove(index);
        self.set_agent_turn_state(cid, AgentTurnState::Idle);
    }
}
