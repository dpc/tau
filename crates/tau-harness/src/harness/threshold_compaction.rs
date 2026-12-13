//! Deferred policy selection and protected threshold starts. An idle timer is
//! only a chance to recheck; the ordinary start event owns all durable work.

use tau_config::settings::{CompactionPolicy, ContextPolicyPoint};

use super::*;
use crate::agent::IdleCompaction;

/// Which policies can supply evidence at this boundary.
#[derive(Clone, Copy)]
enum Checkpoint {
    BeforeInference,
    Idle { elapsed: Duration },
}

impl Checkpoint {
    /// Match the lifecycle point and return the associated delay. When arming,
    /// consider every delay; when expiring, include only rules already due.
    fn policy_delay(self, policy: &CompactionPolicy, new_turn: bool) -> Option<Duration> {
        if !policy.enable {
            return None;
        }
        match (self, policy.when.at) {
            (Self::BeforeInference, ContextPolicyPoint::BeforeInference) => Some(Duration::ZERO),
            (Self::BeforeInference, ContextPolicyPoint::OuterTurnStarting) if new_turn => {
                Some(Duration::ZERO)
            }
            (Self::Idle { elapsed }, ContextPolicyPoint::Idle) => {
                let delay = policy.when.idle?.duration();
                (delay <= elapsed).then_some(delay)
            }
            _ => None,
        }
    }
}

/// Coalesced policy matches against a single provider observation.
struct Selection {
    /// Exact selected branch.
    head: tau_proto::AgentHead,
    /// Qualified provider model.
    model: ModelId,
    /// Status used to match policies.
    status: tau_proto::AgentWorkStatusPhase,
    /// Earliest matching delay (zero before inference).
    delay: Duration,
    /// Threshold and all contributing policy names.
    evidence: tau_proto::ProactiveCompactionEvidence,
}

impl Harness {
    /// Coalesce start and safety rules without treating continuations as
    /// starts.
    pub(super) fn schedule_before_inference_compaction(&mut self, cid: &AgentId) -> bool {
        let Some(selection) = self.threshold_selection(cid, Checkpoint::BeforeInference) else {
            return false;
        };
        let through = selection.head;
        self.publish_threshold_start(cid, selection, Some(through));
        true
    }

    /// Arm only from a live committed finish, never a restored finish repair.
    pub(super) fn arm_idle_compaction(&mut self, cid: &AgentId, finished: Instant) {
        let Some(selection) = self.threshold_selection(
            cid,
            Checkpoint::Idle {
                elapsed: Duration::MAX,
            },
        ) else {
            return;
        };
        let Some(deadline) = finished.checked_add(selection.delay) else {
            return;
        };
        let agent = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .expect("selected loaded agent");
        if !agent.dispatch.pending_prompts.is_empty()
            || !agent.dispatch.pending_message_wakes.is_empty()
        {
            return;
        }
        agent.turn.idle_compaction = Some(IdleCompaction {
            finished,
            deadline,
            head: selection.head,
            model: selection.model,
            prompt: selection.evidence.provider_prompt_id,
            status: selection.status,
        });
    }

    /// Earliest pending opportunity across loaded agents.
    pub(super) fn next_idle_compaction_deadline(&self) -> Option<Instant> {
        self.agent_runtime
            .agent_registry
            .agents
            .values()
            .filter_map(|agent| Some(agent.turn.idle_compaction.as_ref()?.deadline))
            .min()
    }

    /// Consume the cohort before attempting publication. A rejected idle start
    /// has no activation owner to retry it and no timer to reconstruct.
    pub(super) fn expire_idle_compactions(&mut self, deadline: Instant, now: Instant) {
        let due: Vec<_> = self
            .agent_runtime
            .agent_registry
            .agents
            .iter_mut()
            .filter_map(|(cid, agent)| {
                if agent.turn.idle_compaction.as_ref()?.deadline != deadline {
                    return None;
                }
                Some((cid.clone(), agent.turn.idle_compaction.take()?))
            })
            .collect();
        // A receive timeout can cross both deadlines before the main loop gets
        // to check shutdown. Do not turn an expired session into paid work.
        if self
            .runtime_io
            .idle_session
            .deadline()
            .is_some_and(|shutdown| shutdown <= now)
            || self.ui_runtime.shutdown_requested
        {
            return;
        }
        for (cid, timer) in due {
            let Some(target) = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .and_then(|agent| agent.identity.agent_id.as_ref())
            else {
                continue;
            };
            if self.agent_has_idle_preventing_work(&cid, target) {
                continue;
            }
            let elapsed = now.saturating_duration_since(timer.finished);
            let Some(selection) = self.threshold_selection(&cid, Checkpoint::Idle { elapsed })
            else {
                continue;
            };
            if selection.head == timer.head
                && selection.model == timer.model
                && selection.status == timer.status
                && selection.evidence.provider_prompt_id == timer.prompt
            {
                self.publish_threshold_start(&cid, selection, None);
            }
        }
    }

    fn threshold_selection(&self, cid: &AgentId, checkpoint: Checkpoint) -> Option<Selection> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let role_name = self.role_name_for_agent_id(cid);
        let role = self.config.available_roles.get(&role_name)?;
        let new_turn = agent.turn.outer_turn.owned_id().is_none();
        let mut candidates = role
            .compactions
            .iter()
            .filter_map(|(name, policy)| {
                Some((name, policy, checkpoint.policy_delay(policy, new_turn)?))
            })
            .peekable();
        // Avoid model resolution on finishes without an idle policy.
        candidates.peek()?;
        let model = self.model_for_agent_role(agent)?;
        let info = self.provider_runtime.model_info.get(&model)?;
        let agent_id = agent.identity.agent_id.as_ref()?;
        let head = agent
            .identity
            .head
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        if !matches!(
            agent.dispatch.activation_dispatch,
            crate::agent::ActivationDispatchState::None
        ) || self.durable_recovery_blocks_automatic(agent_id.as_str(), &model, head)
        {
            return None;
        }
        let reported = self.automatic_compaction_reported_input_tokens(cid, &model)?;
        let prompt = agent.execution.context_usage_prompt_id.clone()?;
        let status = match checkpoint {
            Checkpoint::Idle { .. } if !agent.turn.terminal_status_was_available => {
                tau_proto::AgentWorkStatusPhase::Done
            }
            Checkpoint::BeforeInference
                if !self
                    .gather_effective_tool_specs_for_role_model(&role_name, Some(&model))
                    .iter()
                    .any(|spec| {
                        self.is_status_capability(spec)
                            && self.tool_identity_is_authorized(&spec.name, Some(cid))
                    }) =>
            {
                tau_proto::AgentWorkStatusPhase::Working
            }
            _ => agent.turn.work_status.phase(),
        };
        let mut names = Vec::new();
        let mut delay = Duration::MAX;
        let mut minimum = None;
        for (name, policy, wait) in candidates {
            if policy
                .when
                .statuses
                .as_ref()
                .is_some_and(|statuses| !statuses.contains(&status))
            {
                continue;
            }
            let Some(threshold) =
                resolve_compaction_policy_threshold(&model, Some(info), policy.threshold)
                    .ok()
                    .flatten()
            else {
                continue;
            };
            if threshold == tau_proto::TokenCount::ZERO || reported < threshold {
                continue;
            }
            minimum = Some(threshold.min(minimum.unwrap_or(threshold)));
            delay = delay.min(wait);
            names.push(name.clone());
        }
        let evidence = tau_proto::ProactiveCompactionEvidence {
            provider_prompt_id: prompt,
            provider_input_tokens: reported,
            threshold: minimum?,
            threshold_source: tau_proto::CompactionThresholdSource::NamedPolicies { names },
        };
        let tree = self.session_runtime.agent_store.agent(agent_id.as_str())?;
        match checkpoint {
            Checkpoint::Idle { .. }
                if agent.dispatch.terminating
                    || !new_turn
                    || tree.standalone_compaction_recovery().is_some()
                    || !tree.historical_proactive_evidence_is_valid(&evidence, &model)
                    || self
                        .prompt_coordination
                        .compaction_runtime
                        .accepted_manual_tools
                        .values()
                        .any(|accepted| &accepted.request.target_agent_id == agent_id) =>
            {
                return None;
            }
            Checkpoint::BeforeInference
                if tree.preceding_compaction_grew(&evidence.provider_prompt_id) =>
            {
                return None;
            }
            _ => {}
        }
        Some(Selection {
            head,
            model,
            status,
            delay,
            evidence,
        })
    }

    fn publish_threshold_start(
        &mut self,
        cid: &AgentId,
        selection: Selection,
        resume_through: Option<tau_proto::AgentHead>,
    ) {
        let agent = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .expect("selected loaded agent");
        let agent_id = agent.identity.agent_id.clone().expect("selected target");
        let originator = agent.identity.originator.clone();
        let index = agent.dispatch.next_prompt_index;
        agent.dispatch.next_prompt_index = index.saturating_add(1);
        let transaction_id = tau_proto::CompactionTransactionId::parse(format!("ct-{index}"))
            .expect("generated compaction transaction id is valid");
        let compact_prompt_id = tau_proto::AgentPromptId::parse(format!("ap-{agent_id}-{index}"))
            .expect("known-safe AgentPromptId must be valid");
        let cut = self.closed_provider_prefix_for_agent(&agent_id, selection.head);
        self.publish_for_agent(
            cid,
            Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
                compact_prompt_id,
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                agent_id,
                transaction_id,
                cut,
                resume_through,
                model: selection.model,
                originator,
                supersedes: None,
                trigger: tau_proto::StandaloneCompactionTrigger::AutomaticThresholdEvidence {
                    evidence: selection.evidence,
                },
            }),
        );
    }
}
