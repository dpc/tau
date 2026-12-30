//! Runtime-only trigger readiness for prompt-injected notifications.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use tau_proto::{AgentId, AgentWorkStatusPhase, ObservationId};

use super::Harness;
use super::subagents_tool::InstalledWaitKind;
use crate::agent::{
    AgentDispatchState, AgentMessageActivationClass, AgentTurnState, DeliveryDeadlineKind,
    DeliverySchedule, PendingMessageWake, PendingMessageWakeSource, PendingPromptSource,
};

fn has_scheduled_notifications(dispatch: &AgentDispatchState) -> bool {
    dispatch
        .pending_prompts
        .iter()
        .any(|prompt| prompt.delivery_schedule.is_some())
        || dispatch
            .pending_message_wakes
            .iter()
            .any(|wake| wake.delivery_schedule.is_some())
}

/// Deferred side effects for one occurrence that became trigger-ready.
struct ReadyDelivery {
    /// Loaded agent that owns the occurrence.
    agent_id: AgentId,
    /// Durable activation observation used to settle waits.
    activation: Option<ObservationId>,
    /// Message-wake branch node and queued-tool preemption eligibility.
    message_wake: Option<(Option<tau_core::NodeId>, bool)>,
}

impl Harness {
    /// Manually release only the currently admitted, selected-branch cohort.
    /// Keep ordinary scheduler ownership and suppression checks; no prompt or
    /// independently retained wake is created by an empty UI submission.
    pub(super) fn flush_pending_input(&mut self, agent_id: &AgentId) {
        let now = Instant::now();
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(agent_id) else {
            return;
        };
        let (selected_nodes, suppress_updates) =
            self.notification_wake_filters(agent_id, agent.dispatch.pending_message_wakes.iter());
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(agent_id) else {
            return;
        };
        let mut observations = Vec::new();
        for prompt in &mut agent.dispatch.pending_prompts {
            prompt.source = match prompt.source {
                // Advice rides an independently authorized turn, even on manual
                // flush.
                PendingPromptSource::TurnAdvisory => continue,
                PendingPromptSource::PassiveBackgroundCompletion => {
                    PendingPromptSource::ActivatingBackgroundCompletion
                }
                PendingPromptSource::PassiveRestoreNotice => PendingPromptSource::General,
                _ => prompt.source.clone(),
            };
            DeliverySchedule::flush_at(&mut prompt.delivery_schedule, now);
            if prompt.creates_inference_activation() && prompt.activation_observation.is_none() {
                let observation = ObservationId::random();
                prompt.activation_observation = Some(observation);
                observations.push((observation, prompt.clone()));
            }
        }
        for wake in &mut agent.dispatch.pending_message_wakes {
            if wake
                .node_id
                .is_some_and(|node| !selected_nodes.contains(&node))
                || (suppress_updates
                    && matches!(
                        wake.source,
                        PendingMessageWakeSource::ToolOutput {
                            terminal: false,
                            ..
                        }
                    ))
            {
                continue;
            }
            DeliverySchedule::flush_at(&mut wake.delivery_schedule, now);
        }
        for (observation, prompt) in observations {
            self.append_prompt_activation_queued(
                agent_id,
                observation,
                prompt.activation_kind(),
                &prompt,
            );
        }
        self.process_notification_delivery_deadlines_at(now);
    }

    /// Reject finite advice that cannot be represented on the receiver's clock.
    /// The pull-only sentinel never participates in timestamp arithmetic.
    pub(super) fn validate_agent_message_delivery_delay(
        &self,
        advice: Option<Duration>,
        received_at: Instant,
    ) -> Result<(), String> {
        if let Some(delay) = advice
            && delay != Duration::MAX
            && received_at.checked_add(delay).is_none()
        {
            return Err(
                "agent-message delivery delay exceeds the monotonic clock range".to_owned(),
            );
        }
        Ok(())
    }

    /// Resolve an authorized receive occurrence without changing its source
    /// class.
    pub(super) fn agent_message_delivery_schedule(
        &self,
        activation_class: AgentMessageActivationClass,
        received_at: Instant,
        advice: Option<Duration>,
    ) -> Result<Option<DeliverySchedule>, String> {
        let policies = self.config.accepted_harness_settings.notification_delivery;
        let policy = match activation_class {
            AgentMessageActivationClass::OrdinaryAgentInput => policies.agent_message,
            AgentMessageActivationClass::IsolatedWatchNotification => policies.status,
        };
        DeliverySchedule::advised(received_at, advice, policy)
    }

    /// Snapshot the configured delivery policy for one visible user prompt.
    pub(super) fn user_prompt_delivery_schedule(
        &self,
        now: Instant,
    ) -> Result<Option<DeliverySchedule>, String> {
        let policy = self
            .config
            .accepted_harness_settings
            .notification_delivery
            .user_prompt;
        if policy.is_immediate() {
            Ok(None)
        } else {
            DeliverySchedule::new(now, policy).map(Some)
        }
    }

    /// Snapshot the configured delivery policy for one activating message wake.
    pub(super) fn message_wake_delivery_schedule(
        &self,
        source: &PendingMessageWakeSource,
        now: Instant,
    ) -> Result<Option<DeliverySchedule>, String> {
        let policies = self.config.accepted_harness_settings.notification_delivery;
        let policy = match source {
            PendingMessageWakeSource::ToolOutput {
                call_id,
                call,
                terminal: false,
                ..
            } => {
                return DeliverySchedule::advised(
                    now,
                    Some(self.tool_output_delay(call_id, *call)),
                    policies.agent_message,
                );
            }
            PendingMessageWakeSource::ToolOutput { terminal: true, .. } => return Ok(None),
            PendingMessageWakeSource::AgentMessageReceived {
                activation_class: AgentMessageActivationClass::OrdinaryAgentInput,
                ..
            } => policies.agent_message,
            PendingMessageWakeSource::AgentMessageReceived {
                activation_class: AgentMessageActivationClass::IsolatedWatchNotification,
                ..
            } => policies.status,
            PendingMessageWakeSource::ExtensionOutput { .. } => return Ok(None),
            PendingMessageWakeSource::MessageFact { .. } => policies.external_message,
        };
        if policy.is_immediate() {
            Ok(None)
        } else {
            DeliverySchedule::new(now, policy).map(Some)
        }
    }

    /// Install legacy local defaults without replacing frozen ingress advice.
    pub(super) fn arm_latest_user_prompt_delivery(
        &mut self,
        agent_id: &AgentId,
    ) -> (Instant, bool) {
        let admitted_at = Instant::now();
        let schedule = self
            .agent_runtime
            .agent_registry
            .agents
            .get(agent_id)
            .and_then(|agent| agent.dispatch.pending_prompts.back())
            .and_then(|prompt| prompt.delivery_schedule.clone())
            .map_or_else(
                || self.user_prompt_delivery_schedule(admitted_at),
                |schedule| Ok(Some(schedule)),
            );
        let delayed = matches!(schedule, Ok(Some(_)));
        match schedule {
            Ok(Some(mut schedule)) => {
                if matches!(
                    self.notification_deadline_kind_for(agent_id),
                    DeliveryDeadlineKind::Unavailable
                ) && self.installed_notification_wait_kind(agent_id).is_none()
                {
                    // Active inference has no interruptible cut, but an already
                    // due idle-class prompt becomes sticky-ready for the next
                    // safe continuation. Exact and any waits retain their own
                    // selected deadlines.
                    schedule.mark_ready_at(DeliveryDeadlineKind::Idle, admitted_at);
                }
                if let Some(prompt) = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get_mut(agent_id)
                    .and_then(|agent| agent.dispatch.pending_prompts.back_mut())
                {
                    prompt.delivery_schedule = Some(schedule);
                }
            }
            Ok(None) => {}
            Err(error) => self.emit_harness_failure(&error),
        }
        (admitted_at, delayed)
    }

    /// Resolve one occurrence's advice against its original receipt cut.
    pub(super) fn arm_latest_message_wake_delivery_with_advice(
        &mut self,
        agent_id: &AgentId,
        received_at: Instant,
        advice: Option<Duration>,
    ) -> (Instant, bool) {
        let source = self
            .agent_runtime
            .agent_registry
            .agents
            .get(agent_id)
            .and_then(|agent| agent.dispatch.pending_message_wakes.back())
            .map(|wake| wake.source.clone());
        let schedule = source.as_ref().map_or(Ok(None), |source| {
            if advice.is_none() {
                self.message_wake_delivery_schedule(source, received_at)
            } else {
                DeliverySchedule::advised(
                    received_at,
                    advice,
                    self.config
                        .accepted_harness_settings
                        .notification_delivery
                        .external_message,
                )
            }
        });
        let delayed = matches!(schedule, Ok(Some(_)));
        match schedule {
            Ok(Some(schedule)) => {
                if let Some(wake) = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get_mut(agent_id)
                    .and_then(|agent| agent.dispatch.pending_message_wakes.back_mut())
                {
                    wake.delivery_schedule = Some(schedule);
                }
            }
            Ok(None) => {}
            Err(error) => self.emit_harness_failure(&error),
        }
        (Instant::now(), delayed)
    }

    /// Return the current deadline selector for one loaded agent.
    pub(super) fn notification_deadline_kind_for(
        &self,
        agent_id: &AgentId,
    ) -> DeliveryDeadlineKind {
        let kind = self.timed_notification_deadline_kind_for(agent_id);
        let input_wait = self.input_wait_call_for(agent_id);
        if !self.queue_prompt_can_activate(agent_id, input_wait) {
            return kind;
        }
        match kind {
            DeliveryDeadlineKind::Idle => DeliveryDeadlineKind::QuiescentIdle,
            DeliveryDeadlineKind::WaitAny if input_wait.is_some() => {
                DeliveryDeadlineKind::QuiescentWaitAny
            }
            DeliveryDeadlineKind::WaitAny => DeliveryDeadlineKind::QuiescentWaiting,
            _ => kind,
        }
    }

    /// Queue prompts can independently activate only where no owned work would
    /// be interrupted. A sole, unclaimed input wait is the explicit exception.
    pub(super) fn queue_prompt_can_activate(
        &self,
        agent_id: &AgentId,
        input_wait: Option<&tau_proto::ToolCallId>,
    ) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(agent_id) else {
            return false;
        };
        if agent.dispatch.terminating
            || agent.dispatch.pending_cancel.is_some()
            || agent.dispatch.in_flight_prompt.is_some()
            || !matches!(
                agent.dispatch.activation_dispatch,
                crate::agent::ActivationDispatchState::None
            )
            || self.has_deferred_prompt_dispatch_for(agent_id)
            || self.provisional_tool_round(agent_id).is_some()
            || self.has_active_wait_tracked_calls_for(agent_id)
            || agent.turn.automatic_compaction.transaction_id().is_some()
            || matches!(
                agent.turn.outer_turn,
                crate::agent::OuterTurnRuntimeState::FinishInFlight(_)
                    | crate::agent::OuterTurnRuntimeState::FinishRetry(_)
            )
        {
            return false;
        }
        match (&agent.turn.turn_state, input_wait) {
            (AgentTurnState::Idle, None) => !self.agent_has_open_foreground_tool_round(agent_id),
            (AgentTurnState::ToolsRunning { remaining_calls }, Some(call_id)) => {
                remaining_calls.sole_remaining() == Some(call_id)
                    && !self
                        .tool_routing
                        .tool_runtime
                        .pending_terminal_observations
                        .contains_key(call_id)
            }
            _ => false,
        }
    }

    /// Preserve the existing deadline classes independently of queue
    /// eligibility.
    fn timed_notification_deadline_kind_for(&self, agent_id: &AgentId) -> DeliveryDeadlineKind {
        match self.installed_notification_wait_kind(agent_id) {
            Some(InstalledWaitKind::ExactTool) => return DeliveryDeadlineKind::WaitTool,
            Some(InstalledWaitKind::Any) => return DeliveryDeadlineKind::WaitAny,
            None => {}
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(agent_id) else {
            return DeliveryDeadlineKind::Unavailable;
        };
        if agent.dispatch.terminating
            || agent.dispatch.in_flight_prompt.is_some()
            || !matches!(
                agent.dispatch.activation_dispatch,
                crate::agent::ActivationDispatchState::None
            )
            || !matches!(agent.turn.turn_state, AgentTurnState::Idle)
            || self.has_deferred_prompt_dispatch_for(agent_id)
            || self.agent_has_open_foreground_tool_round(agent_id)
        {
            return DeliveryDeadlineKind::Unavailable;
        }
        if agent.turn.work_status.phase() == AgentWorkStatusPhase::Waiting {
            DeliveryDeadlineKind::WaitAny
        } else {
            DeliveryDeadlineKind::Idle
        }
    }

    /// Return the earliest currently applicable notification-delivery deadline.
    pub(super) fn next_notification_delivery_deadline(&self) -> Option<Instant> {
        self.agent_runtime
            .agent_registry
            .agents
            .iter()
            .flat_map(|(agent_id, agent)| {
                let mut kind = None;
                agent
                    .dispatch
                    .pending_prompts
                    .iter()
                    .filter_map(|prompt| prompt.delivery_schedule.as_ref())
                    .chain(
                        agent
                            .dispatch
                            .pending_message_wakes
                            .iter()
                            .filter_map(|wake| wake.delivery_schedule.as_ref()),
                    )
                    .filter_map(move |schedule| {
                        schedule.deadline(
                            *kind.get_or_insert_with(|| {
                                self.notification_scheduling_kind_for(agent_id)
                            }),
                        )
                    })
            })
            .min()
    }

    /// Outside deadline dispatch, service notifications on admission. During
    /// dispatch the scheduler owns the next cohort: scanning at wall time from
    /// a delivery callback could activate input past an earlier timeout.
    pub(super) fn process_notification_delivery_deadlines_at(&mut self, now: Instant) {
        if self.agent_runtime.agent_watch.work_wait_cut.is_none() {
            self.process_notification_cohort_at(now);
        }
    }

    /// Mark one bounded due cohort ready before advancing ordinary scheduling.
    pub(super) fn process_notification_cohort_at(&mut self, now: Instant) {
        const MAX_READY_PER_CYCLE: usize = 256;

        let agent_ids: Vec<_> = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .filter(|(_, agent)| has_scheduled_notifications(&agent.dispatch))
            .map(|(agent_id, _)| agent_id.clone())
            .collect();
        let mut activations = Vec::new();
        let mut remaining = MAX_READY_PER_CYCLE;
        for agent_id in agent_ids {
            if remaining == 0 {
                break;
            }
            let kind = self.notification_scheduling_kind_for(&agent_id);
            let Some(agent) = self.agent_runtime.agent_registry.agents.get(&agent_id) else {
                continue;
            };
            let (selected_nodes, suppress_updates) = self.notification_wake_filters(
                &agent_id,
                agent
                    .dispatch
                    .pending_message_wakes
                    .iter()
                    .filter(|wake| wake.delivery_schedule.is_some()),
            );
            let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&agent_id) else {
                continue;
            };
            for prompt in &mut agent.dispatch.pending_prompts {
                if remaining == 0 {
                    break;
                }
                if let Some(schedule) = prompt.delivery_schedule.as_mut() {
                    let newly_ready = schedule.mark_ready_at(kind, now);
                    if (newly_ready || schedule.is_ready_at(kind, now))
                        && schedule.take_ready_activation(kind)
                    {
                        remaining -= 1;
                        activations.push(ReadyDelivery {
                            agent_id: agent_id.clone(),
                            activation: prompt.activation_observation,
                            message_wake: None,
                        });
                    }
                }
            }
            for wake in &mut agent.dispatch.pending_message_wakes {
                if remaining == 0 {
                    break;
                }
                if let Some(schedule) = wake.delivery_schedule.as_mut() {
                    schedule.mark_ready_at(kind, now);
                    let applies = wake
                        .node_id
                        .is_none_or(|node| selected_nodes.contains(&node));
                    let suppressed = suppress_updates
                        && matches!(
                            wake.source,
                            PendingMessageWakeSource::ToolOutput {
                                terminal: false,
                                ..
                            }
                        );
                    if applies && !suppressed && schedule.take_ready_activation(kind) {
                        remaining -= 1;
                        activations.push(ReadyDelivery {
                            agent_id: agent_id.clone(),
                            activation: wake.activation_observation,
                            message_wake: Some((
                                wake.node_id,
                                matches!(
                                    wake.source,
                                    PendingMessageWakeSource::AgentMessageReceived { .. }
                                ),
                            )),
                        });
                    }
                }
            }
        }
        if activations.is_empty() {
            return;
        }
        for ReadyDelivery {
            agent_id,
            activation,
            message_wake,
        } in activations
        {
            if let Some((node_id, _)) = message_wake
                && !self.notification_wake_applies_to_selected_branch(&agent_id, node_id)
            {
                continue;
            }
            if let Some(activation) = activation {
                self.activate_waits_for(&agent_id, activation);
            }
            if message_wake.is_some_and(|(_, preempts)| preempts) {
                self.preempt_queued_tool_calls_for_message_received(&agent_id);
            }
            self.terminalize_uncertain_marked_owner_for_live_activation(&agent_id);
        }
        self.seal_provisional_tool_rounds_at(now);
        self.try_advance_queue();
    }

    /// Ready input may request sealing a provisional round, but never makes
    /// that still-open round directly dispatchable.
    fn notification_scheduling_kind_for(&self, agent_id: &AgentId) -> DeliveryDeadlineKind {
        let kind = self.notification_deadline_kind_for(agent_id);
        if kind == DeliveryDeadlineKind::Unavailable
            && self.provisional_tool_round(agent_id).is_some()
        {
            self.provisional_notification_kind(agent_id)
        } else {
            kind
        }
    }

    /// Process immediate deadlines after one newly admitted runtime obligation.
    pub(super) fn process_new_notification_delivery(&mut self, admitted_at: Instant) {
        self.process_notification_delivery_deadlines_at(admitted_at);
    }

    /// Return whether an unmaterialized or selected-branch wake may act now.
    fn notification_wake_applies_to_selected_branch(
        &self,
        agent_id: &AgentId,
        node_id: Option<tau_core::NodeId>,
    ) -> bool {
        let Some(node_id) = node_id else {
            return true;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(agent_id) else {
            return false;
        };
        agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|durable_id| self.session_runtime.agent_store.agent(durable_id))
            .is_some_and(|tree| {
                tree.is_ancestor_head(
                    tau_proto::AgentHead::Node(node_id),
                    agent
                        .identity
                        .head
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                )
            })
    }

    /// Compute only the wake filters the caller needs before mutating queued
    /// schedules.
    fn notification_wake_filters<'a>(
        &self,
        agent_id: &AgentId,
        mut wakes: impl Iterator<Item = &'a PendingMessageWake> + Clone,
    ) -> (HashSet<tau_core::NodeId>, bool) {
        let selected_nodes = if wakes.clone().any(|wake| wake.node_id.is_some()) {
            self.notification_selected_branch_nodes(agent_id)
        } else {
            HashSet::new()
        };
        let suppress_updates = wakes.any(|wake| {
            matches!(
                wake.source,
                PendingMessageWakeSource::ToolOutput {
                    terminal: false,
                    ..
                }
            )
        }) && self.suppresses_tool_update_wakes(agent_id);
        (selected_nodes, suppress_updates)
    }

    /// Materialize selected-branch membership for node-backed wakes.
    pub(super) fn notification_selected_branch_nodes(
        &self,
        agent_id: &AgentId,
    ) -> HashSet<tau_core::NodeId> {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(agent_id) else {
            return HashSet::new();
        };
        agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|durable_id| self.session_runtime.agent_store.agent(durable_id))
            .map(|tree| {
                tree.branch_node_ids_from(agent.identity.head)
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default()
    }
}
