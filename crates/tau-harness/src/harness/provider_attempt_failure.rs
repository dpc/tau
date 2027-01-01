//! Canonical finite failures and durable retry debt, separate from assistant
//! output.

use std::time::SystemTime;

use tau_provider::retry_policy::{
    PromptRetryDisposition, PromptRetryPolicy, PromptRetryState, RetryClass, stable_retry_hash,
};

use super::*;

/// Converts a provider's normalized observation into the shared scheduling
/// policy.
fn retry_class(
    category: tau_proto::ProviderRetryCategory,
    incomplete_thinking: bool,
) -> RetryClass {
    match category {
        tau_proto::ProviderRetryCategory::Transport => RetryClass::Transport,
        tau_proto::ProviderRetryCategory::Overload => RetryClass::Overload,
        tau_proto::ProviderRetryCategory::Throttle => RetryClass::Throttle,
        tau_proto::ProviderRetryCategory::UsageWindow => RetryClass::UsageWindow,
        tau_proto::ProviderRetryCategory::Account => RetryClass::Account,
        tau_proto::ProviderRetryCategory::Auth => RetryClass::Auth,
        tau_proto::ProviderRetryCategory::Unknown if incomplete_thinking => {
            RetryClass::IncompleteThinking
        }
        tau_proto::ProviderRetryCategory::Unknown => RetryClass::Unknown,
    }
}

impl Harness {
    /// Return a rejected checkpoint's retry to the scheduler without starting a
    /// new activation or keeping the provider's execution grant.
    pub(super) fn park_capacity_blocked_provider_retry(&mut self, event: &Event) -> bool {
        let Event::AgentInferenceDispatchStarted(started) = event else {
            return false;
        };
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(started.agent_id.as_str()))
        else {
            return false;
        };
        let agent = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("loaded agent");
        let path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
            agent_prompt_id,
            through,
            retry,
            ..
        } = &mut agent.dispatch.activation_dispatch
        else {
            return false;
        };
        if *agent_prompt_id != started.agent_prompt_id || *through != started.through {
            return false;
        }
        let Some(mut retry) = retry.take() else {
            return false;
        };
        // Cancellation while intercepted had no routed prompt. Since the
        // checkpoint did not commit, the original attempt still owns the stop.
        let cancelled = agent
            .dispatch
            .pending_cancel
            .take_if(|cancel| cancel.agent_prompt_id.is_none())
            .is_some();
        retry.waiting_for_capacity = true;
        agent.dispatch.activation_dispatch = path_crate_agent::ActivationDispatchState::None;
        self.prompt_coordination
            .provider_admission
            .retries
            .insert(cid.clone(), *retry);
        self.prompt_coordination
            .prompt_runtime
            .pending_materialization_timings
            .remove(&started.agent_prompt_id);
        self.release_provider_attempt_tracking(&started.agent_prompt_id);
        if cancelled {
            self.cancel_provider_retry(&cid, None);
        }
        true
    }

    /// Reprepare each held attempt once on this capacity edge. Another Full
    /// can park it again while this batch runs.
    pub(super) fn resume_capacity_blocked_provider_retries(&mut self) {
        let ready = self
            .prompt_coordination
            .provider_admission
            .retries
            .iter_mut()
            .filter_map(|(cid, retry)| {
                std::mem::take(&mut retry.waiting_for_capacity).then(|| {
                    (
                        cid.clone(),
                        retry.checkpoint.as_ref().map(|c| c.activation_cut),
                    )
                })
            })
            .collect::<Vec<_>>();
        for (cid, cut) in ready {
            self.checkpoint_or_send_prompt(&cid, cut);
        }
    }

    /// Publishes display/watch state from committed retry authority, not from
    /// provider-owned scheduling or another accounting report.
    fn publish_committed_retry_status(
        &mut self,
        cid: &AgentId,
        failed: &tau_proto::ProviderAttemptFailed,
        remaining_millis: u64,
        started: &tau_proto::AgentPromptStarted,
    ) {
        let attempt = u32::try_from(failed.retry.failed_attempts).unwrap_or(u32::MAX);
        let delay = Duration::from_millis(remaining_millis);
        let seconds = u32::try_from(delay.as_millis().div_ceil(1_000)).unwrap_or(u32::MAX);
        let class = retry_class(failed.retry.category, failed.retry.incomplete_thinking);
        let reason = failed.error.as_ref().map_or_else(
            || class.public_reason().to_owned(),
            |detail| format!("{}: {detail}", class.public_reason()),
        );
        let recovery = match (started.operation, class) {
            (_, RetryClass::IncompleteThinking) => {
                "Tau will retry once. If thinking ends incomplete again, Tau will stop."
            }
            (tau_proto::PromptOperation::StandaloneCompaction, RetryClass::Transport) => {
                "Compaction remains pending; Tau will retry connection failures in bounded bursts. Use :retry to retry now, or cancel to stop. Restart requires explicit compaction recovery."
            }
            (tau_proto::PromptOperation::StandaloneCompaction, _) => {
                "Compaction retries are limited; exhaustion pauses inference until explicit compaction recovery."
            }
            _ => "Tau will keep trying; cancel the prompt to stop.",
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid)
            && !agent.turn.lifecycle_notification_only_turn
        {
            self.update_agent_watch_provider_status(
                failed.agent_id.as_str(),
                tau_proto::AgentWatchProviderStatusNotification {
                    session_id: self.session_runtime.current_session_id.clone(),
                    subscription_id: String::new(),
                    turn_generation: agent.turn.turn_generation,
                    agent_prompt_id: failed.agent_prompt_id.clone(),
                    state: tau_proto::AgentWatchProviderState::Retrying {
                        category: watch_category_for_retry(failed.retry.category),
                        attempt,
                        next_retry_delay_secs: seconds,
                    },
                    initial: false,
                },
            );
        }
        self.publish_event(
            Some(crate::harness::harness_connection_id()),
            Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
                agent_prompt_id: failed.agent_prompt_id.clone(),
                agent_id: cid.clone(),
                deltas: Vec::new(),
                response_stats: None,
                compaction: None,
                status: Some(tau_proto::ProviderResponseStatusUpdate {
                    text: format!(
                        "{reason}; next attempt in about {} (attempt {attempt}). {recovery}",
                        tau_proto::format_approximate_duration_secs(delay.as_secs()),
                    ),
                    clear_response: true,
                    retry: Some(tau_proto::ProviderRetryStatus {
                        category: failed.retry.category,
                        attempt,
                        next_retry_delay_secs: seconds,
                    }),
                    native_tool: None,
                }),
                originator: started.originator.clone(),
            }),
        );
    }

    /// Cancels content-free retry debt without inventing another provider
    /// outcome or charging an attempt that never ran.
    pub(super) fn cancel_provider_retry(
        &mut self,
        cid: &AgentId,
        target: Option<&AgentPromptId>,
    ) -> bool {
        let Some(retry) = self.prompt_coordination.provider_admission.retries.get(cid) else {
            return false;
        };
        if target.is_some_and(|target| {
            target != &retry.failed.agent_prompt_id
                && target != &retry.failed.retry.successor_agent_prompt_id
        }) {
            return false;
        }
        self.retire_provider_retry(cid, false);
        true
    }

    /// Check the durable branch cut, including input released by failure.
    pub(super) fn inference_retry_selected(
        &self,
        failed: &tau_proto::ProviderAttemptFailed,
    ) -> bool {
        self.session_runtime
            .agent_store
            .agent(failed.agent_id.as_str())
            .and_then(tau_core::AgentTree::pending_inference_retry)
            .is_some_and(|pending| pending.agent_prompt_id == failed.agent_prompt_id)
    }

    /// Navigation and failure can commit in either order. A parked retry can
    /// also be waiting for capacity without a preparation or a deadline.
    pub(super) fn retire_abandoned_provider_retry(&mut self, cid: &AgentId) {
        if let Some(retry) = self.prompt_coordination.provider_admission.retries.get(cid)
            && retry.checkpoint.is_some()
            && !self.inference_retry_selected(&retry.failed)
        {
            self.retire_provider_retry(cid, true);
        }
    }

    /// Route loss can settle a transaction before the scheduler delivers
    /// its successor. The committed failure is already the terminal fact.
    pub(super) fn retire_failed_compaction_retry(
        &mut self,
        failed: &tau_proto::AgentStandaloneCompactionFailed,
    ) {
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(failed.agent_id.as_str()))
        else {
            return;
        };
        let Some(retry) = self
            .prompt_coordination
            .provider_admission
            .retries
            .get(&cid)
        else {
            return;
        };
        if retry.checkpoint.is_none()
            && self
                .session_runtime
                .agent_store
                .agent(failed.agent_id.as_str())
                .and_then(|tree| tree.standalone_compaction_start(&failed.transaction_id))
                .is_some_and(|start| start.compact_prompt_id == retry.failed.retry.episode_id)
        {
            let retry = self.take_provider_retry(&cid);
            self.release_provider_attempt_tracking(&retry.failed.retry.successor_agent_prompt_id);
        }
    }

    fn take_provider_retry(&mut self, cid: &AgentId) -> provider_retry_work::ProviderRetryWork {
        let retry = self
            .prompt_coordination
            .provider_admission
            .retries
            .remove(cid)
            .expect("retry");
        self.prompt_coordination
            .provider_admission
            .deadlines
            .remove(&(retry.due, cid.clone()));
        let snapshots = &mut self.agent_runtime.agent_watch.provider_status;
        let id = retry.failed.agent_id.as_str();
        if snapshots.get(id).is_some_and(|status| {
            status.agent_prompt_id == retry.failed.agent_prompt_id
                && matches!(
                    status.state,
                    tau_proto::AgentWatchProviderState::Retrying { .. }
                )
        }) {
            snapshots.remove(id);
        }
        retry
    }

    fn retire_provider_retry(&mut self, cid: &AgentId, abandoned_retry: bool) {
        self.release_provider_attempt_for_agent(cid);
        let retry = self.take_provider_retry(cid);
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.invalidate_inline_compaction();
        }
        // Escape already queued the stop if it arrived during failure
        // publication.
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && agent
                .dispatch
                .pending_cancel
                .as_ref()
                .and_then(|cancel| cancel.agent_prompt_id.as_ref())
                == Some(&retry.failed.agent_prompt_id)
        {
            agent.dispatch.pending_cancel = None;
        } else if !abandoned_retry {
            self.publish_event(
                None,
                Event::UiCancelPrompt(tau_proto::UiCancelPrompt {
                    session_id: self.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(retry.failed.agent_id.clone()),
                    agent_prompt_id: Some(retry.failed.agent_prompt_id.clone()),
                }),
            );
        }
        if retry.checkpoint.is_none() {
            self.cancel_running_compaction(cid, &retry.failed.retry.successor_agent_prompt_id);
            return;
        }
        let originator = self
            .session_runtime
            .agent_store
            .agent(retry.failed.agent_id.as_str())
            .and_then(|tree| tree.prompt_started(&retry.failed.agent_prompt_id))
            .map(|started| started.originator.clone())
            .unwrap_or_default();
        let automatic_compaction_decision = self.retry_cancellation_decision(cid, &retry);
        let prompt = retry.failed.agent_prompt_id;
        self.publish_event_for_agent_with_completion(
            cid,
            None,
            Event::AgentPromptTerminated(tau_proto::AgentPromptTerminated {
                agent_id: retry.failed.agent_id,
                agent_prompt_id: prompt.clone(),
                reason: tau_proto::AgentPromptTerminationReason::Canceled,
                originator,
                automatic_compaction_decision,
            }),
            Some(AgentPublishCompletion::LocalDispatchFailure {
                agent_prompt_id: prompt,
                abandoned_retry,
            }),
            false,
        );
    }

    /// Only an ordinary selected cancellation ends the captured turn. Unload,
    /// branch abandonment and post-compaction checkpoint cleanup cannot start
    /// maintenance.
    fn retry_cancellation_decision(
        &mut self,
        cid: &AgentId,
        retry: &provider_retry_work::ProviderRetryWork,
    ) -> Option<tau_proto::AutomaticCompactionDecision> {
        let checkpoint = retry.checkpoint.as_ref()?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(retry.failed.agent_id.as_str())?;
        let turn = tree
            .prompt_started(&retry.failed.agent_prompt_id)?
            .outer_turn_id
            .as_ref()?;
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        if checkpoint.transaction_id.is_some()
            || retry.finish_policies.is_empty()
            || agent.dispatch.terminating
            || agent.turn.outer_turn.owned_id() != Some(turn)
            || !tree.outer_turn_is_open(turn)
            || tree.pending_inference_retry()?.agent_prompt_id != retry.failed.agent_prompt_id
        {
            return None;
        }
        // Project status without installing a live terminal. The cancellation
        // may still park or lose its branch, and must not arm idle maintenance.
        let reported_input =
            self.automatic_compaction_reported_input_tokens(cid, &checkpoint.model);
        let prepared = self.prepare_automatic_compaction_decision_after_terminal(
            cid,
            checkpoint.model.clone(),
            reported_input,
            None,
            &retry.finish_policies,
            terminal_policy_projection::TerminalPolicyProjection {
                status_was_available: Some(retry.status_was_available),
                ..Default::default()
            },
        );
        let decision = prepared.decision.clone();
        self.apply_automatic_compaction_preparation(cid, prepared);
        decision
    }

    /// Atomically transfers one parked obligation to a user probe without
    /// resetting its failure count or permitting a second successor.
    pub(super) fn retry_provider_attempt_now(
        &mut self,
        cid: &AgentId,
        target: Option<&AgentPromptId>,
    ) -> bool {
        let Some(retry) = self.prompt_coordination.provider_admission.retries.get(cid) else {
            return false;
        };
        if retry.manual_probe
            || self
                .prompt_coordination
                .provider_admission
                .pending
                .get(cid)
                .is_some_and(|pending| pending.parked_until.is_none())
            || target.is_some_and(|target| {
                target != &retry.failed.agent_prompt_id
                    && target != &retry.failed.retry.successor_agent_prompt_id
            })
        {
            return false;
        }
        self.release_provider_attempt_for_agent(cid);
        let state = &mut self.prompt_coordination.provider_admission;
        let retry = state.retries.get_mut(cid).expect("owned retry");
        state.deadlines.remove(&(retry.due, cid.clone()));
        retry.due = Instant::now();
        retry.manual_probe = true;
        let cut = retry
            .checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.activation_cut);
        self.checkpoint_or_send_prompt(cid, cut);
        true
    }

    /// Retires only the completed attempt after its exact retry debt commits.
    pub(super) fn complete_provider_attempt_failure(
        &mut self,
        cid: &AgentId,
        prompt: &AgentPromptId,
    ) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        let Some(agent_id) = agent.identity.agent_id.as_ref() else {
            return;
        };
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id.as_str()) else {
            return;
        };
        let Some(failed) = tree.provider_attempt_failure(prompt).cloned() else {
            return;
        };
        let checkpoint = tree.provider_retry_checkpoint(prompt).cloned();
        let started = tree.prompt_started(prompt).cloned();
        let ordinary_model = started
            .as_ref()
            .filter(|started| started.operation == tau_proto::PromptOperation::Inference)
            .map(|started| started.model.clone());
        if let Some(model) = ordinary_model {
            if let Some(usage) = failed.usage.as_ref() {
                let totals = &mut self.session_runtime.current_session_state.token_usage;
                totals.add_sent(&model, usage.prompt_sent_tokens, usage.prompt_cached_tokens);
                totals.add_received(&model, usage.response_received_tokens);
            }
            if let Some(increment) = failed.estimated_api_cost_increment {
                self.add_estimated_cost_increment(cid, increment, None);
            } else {
                self.emit_agent_stats_updated_from(cid, None);
            }
        }
        let wall_millis = u64::try_from(
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let remaining = failed
            .retry
            .not_before_unix_millis
            .saturating_sub(wall_millis)
            .min(failed.retry.delay_millis);
        let due =
            provider_retry_work::retry_deadline(Instant::now(), Duration::from_millis(remaining));
        let status_remaining = remaining.max(
            u64::try_from(self.provider_attempt_cooldown_remaining(cid).as_millis())
                .unwrap_or(u64::MAX),
        );
        self.prompt_coordination
            .provider_admission
            .pending
            .remove(cid);
        let runtime = &mut self.prompt_coordination.prompt_runtime;
        let finish_policies = runtime
            .compaction_policies
            .remove(prompt)
            .unwrap_or_default();
        let status_was_available = runtime.trailer_prompts.status.contains(prompt);
        self.discard_finished_response_prompt_tracking(prompt);
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.in_flight_prompt = None;
            if checkpoint.is_some() {
                if let Some(inline) = &mut agent.dispatch.inline_compaction
                    && inline.attempt.as_ref() == Some(prompt)
                {
                    inline.attempt = Some(failed.retry.successor_agent_prompt_id.clone());
                }
                agent.dispatch.activation_dispatch =
                    path_crate_agent::ActivationDispatchState::None;
            } else if let path_crate_agent::ActivationDispatchState::Running {
                active_attempt_id,
                ..
            } = &mut agent.dispatch.activation_dispatch
            {
                *active_attempt_id = failed.retry.successor_agent_prompt_id.clone();
            }
        }
        if let Some(started) = started.as_ref()
            && (checkpoint.is_none() || self.inference_retry_selected(&failed))
        {
            self.publish_committed_retry_status(cid, &failed, status_remaining, started);
        }
        let state = &mut self.prompt_coordination.provider_admission;
        if let Some(previous) = state.retries.remove(cid) {
            state.deadlines.remove(&(previous.due, cid.clone()));
        }
        state.deadlines.insert((due, cid.clone()));
        state.retries.insert(
            cid.clone(),
            provider_retry_work::ProviderRetryWork {
                waiting_for_turn_floor: false,
                waiting_for_capacity: false,
                failed,
                checkpoint,
                due,
                manual_probe: false,
                finish_policies,
                status_was_available,
                restore_profile: false,
            },
        );
        // Escape may have waited behind the canonical failure. Retire the
        // just-created debt before any scheduler can claim its successor.
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && agent
                .dispatch
                .pending_cancel
                .as_ref()
                .and_then(|cancel| cancel.agent_prompt_id.as_ref())
                == Some(prompt)
        {
            self.cancel_provider_retry(cid, Some(prompt));
        } else {
            self.retire_abandoned_provider_retry(cid);
        }
    }

    /// Rebuilds only ordinary committed debt on cold load. A wall-clock jump
    /// cannot extend its remaining delay beyond the recorded independent delay.
    pub(super) fn restore_committed_provider_retry(&mut self, cid: &AgentId) -> bool {
        if self
            .prompt_coordination
            .provider_admission
            .retries
            .contains_key(cid)
        {
            return true;
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        let Some(agent_id) = agent.identity.agent_id.as_ref() else {
            return false;
        };
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id.as_str()) else {
            return false;
        };
        let Some(failed) = tree.pending_inference_retry().cloned() else {
            return false;
        };
        let started = tree.prompt_started(&failed.agent_prompt_id).cloned();
        let Some(checkpoint) = tree
            .provider_retry_checkpoint(&failed.agent_prompt_id)
            .cloned()
        else {
            return false;
        };
        if let Some(turn) = started
            .as_ref()
            .and_then(|started| started.outer_turn_id.as_ref())
            && tree.outer_turn_is_open(turn)
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
        {
            agent.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::Active(turn.clone());
        }
        let wall = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let wall_millis = u64::try_from(wall.as_millis()).unwrap_or(u64::MAX);
        let remaining = failed
            .retry
            .not_before_unix_millis
            .saturating_sub(wall_millis)
            .min(failed.retry.delay_millis);
        let due =
            provider_retry_work::retry_deadline(Instant::now(), Duration::from_millis(remaining));
        if let Some(started) = started {
            self.publish_committed_retry_status(cid, &failed, remaining, &started);
        }
        let state = &mut self.prompt_coordination.provider_admission;
        state.deadlines.insert((due, cid.clone()));
        state.retries.insert(
            cid.clone(),
            provider_retry_work::ProviderRetryWork {
                waiting_for_turn_floor: false,
                waiting_for_capacity: false,
                failed,
                checkpoint: Some(checkpoint),
                due,
                manual_probe: false,
                // AgentPromptStarted does not persist policies or trailer
                // availability. Never infer a paid obligation from new settings
                // during recovery.
                finish_policies: BTreeMap::new(),
                status_was_available: false,
                restore_profile: true,
            },
        );
        true
    }

    /// Earliest bounded retry wake, shared by ordinary and standalone
    /// operations.
    pub(super) fn next_provider_retry_deadline(&self) -> Option<Instant> {
        self.runnable_retry_deadlines().next().map(|(due, _)| *due)
    }

    /// Startup pumps timers before restored agents have context. Do not
    /// consume their wake before dispatch is possible, or spin on an expired
    /// deadline while waiting for readiness.
    fn runnable_retry_deadlines(&self) -> impl Iterator<Item = &(Instant, AgentId)> {
        let state = &self.prompt_coordination.provider_admission;
        state.deadlines.iter().filter(|(_, cid)| {
            !state
                .retries
                .get(cid)
                .is_some_and(|retry| retry.restore_profile)
                || self.agent_context_ready_for(cid)
        })
    }

    /// Resumes one due cohort without moving a materialized request through
    /// time.
    pub(super) fn process_provider_retry_deadlines(&mut self, now: Instant) {
        let due: Vec<_> = self
            .runnable_retry_deadlines()
            .take_while(|(due, _)| *due <= now)
            .take(64)
            .cloned()
            .collect();
        for (deadline, cid) in due {
            self.prompt_coordination
                .provider_admission
                .deadlines
                .remove(&(deadline, cid.clone()));
            if self
                .prompt_coordination
                .provider_admission
                .pending
                .contains_key(&cid)
            {
                self.resume_parked_provider_attempt(&cid);
                continue;
            }
            let cut = self
                .prompt_coordination
                .provider_admission
                .retries
                .get(&cid)
                .and_then(|retry| retry.checkpoint.as_ref())
                .map(|checkpoint| checkpoint.activation_cut);
            self.checkpoint_or_send_prompt(&cid, cut);
        }
    }

    /// Accepts one exact-source failure and retains its canonical publication.
    pub(super) fn process_provider_attempt_failure(
        &mut self,
        source: &tau_proto::ConnectionId,
        mut report: tau_proto::ProviderAttemptFailedReport,
        admitted_terminal_owner: Option<AgentId>,
    ) {
        if !self.provider_prompt_owner_matches(
            source,
            &report.agent_prompt_id,
            tau_proto::EventName::PROVIDER_ATTEMPT_FAILED_REPORTED,
        ) && admitted_terminal_owner.is_none()
        {
            return;
        }
        let Some(cid) = admitted_terminal_owner
            .clone()
            .or_else(|| self.agent_id_for_prompt(&report.agent_prompt_id))
        else {
            return;
        };
        if self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
        {
            return;
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(&cid) else {
            return;
        };
        let Some(agent_id) = agent.identity.agent_id.as_ref() else {
            return;
        };
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id.as_str()) else {
            return;
        };
        let Some(started) = tree.prompt_started(&report.agent_prompt_id).cloned() else {
            return;
        };
        if started.agent_id != report.agent_id
            || !tree.provider_attempt_is_unresolved(&report.agent_prompt_id)
            || tree
                .provider_attempt_failure(&report.agent_prompt_id)
                .is_some()
        {
            return;
        }
        if started.operation == tau_proto::PromptOperation::StandaloneCompaction {
            report.dispatch_to_first_semantic_us = None;
        }
        let previous = tree.provider_retry_state(&report.agent_prompt_id);
        let episode_id = tree.provider_episode_id(&report.agent_prompt_id).clone();
        let mut cadence =
            previous.map_or_else(PromptRetryState::default, |failed| PromptRetryState {
                attempts: failed.retry.failed_attempts,
                previous: failed.retry.previous_delay_millis,
                current: failed.retry.current_delay_millis,
            });
        let class = retry_class(report.category, report.incomplete_thinking);
        let repeated = class == RetryClass::IncompleteThinking
            && previous.is_some_and(|failed| {
                retry_class(failed.retry.category, failed.retry.incomplete_thinking) == class
            });
        self.start_turn_floor(&cid, &report.agent_prompt_id);
        let disposition = if repeated {
            PromptRetryDisposition::Terminal(provider_attempt_admission::attempt_after_failures(
                cadence.attempts,
            ))
        } else {
            PromptRetryPolicy::for_operation(started.operation)
                .after_failure(cadence.attempts, class)
        };
        self.prompt_coordination
            .prompt_runtime
            .agents
            .entry(report.agent_prompt_id.clone())
            .or_insert_with(|| cid.clone());
        if let Some(usage) = report.usage.as_ref() {
            let accounting = Self::failed_attempt_terminal(
                report.clone(),
                started.originator.clone(),
                tau_proto::ProviderAttempt::ONE,
            );
            let reported_ceiling = usage.prompt_cache_read_ceiling_tokens;
            report.usage = self.prepare_finished_response_usage(
                &accounting,
                Some(usage.prompt_sent_tokens),
                Some(usage.prompt_cached_tokens),
                Some(usage.response_received_tokens),
            );
            if let Some(usage) = &report.usage {
                Self::warn_invalid_cache_read_ceiling(
                    &report.agent_prompt_id,
                    usage,
                    reported_ceiling,
                );
            }
        }
        let mut delay = cadence.next_delay(class, episode_id.as_str(), Duration::from_secs(10));
        if let PromptRetryDisposition::TransportBackoff(backoff) = disposition {
            delay = backoff;
            cadence.previous = 0;
            cadence.current = 0;
        }
        let policy_delay = delay;
        let mut shared_delay = delay;
        // Usage telemetry is never permission to delay paid work.
        if class != RetryClass::UsageWindow
            && let Some(hint) = report.retry_after_millis
        {
            let jitter = 1_000 * (1 + stable_retry_hash(episode_id.as_str(), cadence.attempts) % 5);
            shared_delay = shared_delay.max(Duration::from_millis(hint));
            delay = delay.max(Duration::from_millis(hint.saturating_add(jitter)));
        }
        if self.handle_profile_cooldown(&cid, class, shared_delay) {
            delay = policy_delay;
        }
        // Exhausting this operation does not revoke throttling evidence for
        // other work using the same provider profile.
        if let PromptRetryDisposition::Terminal(attempt) = disposition {
            self.finish_exhausted_provider_attempt(
                source,
                report,
                started.originator,
                attempt,
                admitted_terminal_owner,
            );
            return;
        }
        if started.operation == tau_proto::PromptOperation::StandaloneCompaction {
            let attempt = tau_proto::ProviderAttempt::new(
                u32::try_from(cadence.attempts).expect("standalone attempt is bounded"),
            )
            .expect("attempt is one-based");
            let mut accounting =
                Self::failed_attempt_terminal(report.clone(), started.originator.clone(), attempt);
            let price = self.prepare_finished_response_estimated_cost(&accounting);
            accounting.estimated_api_cost_rates = price.as_ref().map(|price| price.rates);
            accounting.estimated_api_cost_increment = price.as_ref().map(|price| price.increment);
            let prepared = self.prepare_standalone_accounting(&accounting, false);
            self.apply_standalone_accounting(&accounting, prepared);
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            return;
        };
        let successor = AgentPromptId::parse(format!(
            "ap-{}-{}",
            started.agent_id, agent.dispatch.next_prompt_index
        ))
        .expect("known-safe prompt identity");
        agent.dispatch.next_prompt_index = agent.dispatch.next_prompt_index.saturating_add(1);
        let delay_millis = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let now_millis = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
        let rates = report.usage.as_ref().map(|_| {
            self.prompt_coordination
                .prompt_runtime
                .estimated_cost_rates
                .get(&report.agent_prompt_id)
                .copied()
                .unwrap_or(tau_proto::ESTIMATED_API_COST_FALLBACK)
        });
        let increment = report
            .usage
            .as_ref()
            .zip(rates)
            .map(|(usage, rates)| tau_proto::EstimatedApiCost::for_usage(usage, rates));
        let failed = tau_proto::ProviderAttemptFailed {
            dispatch_to_first_semantic_us: report.dispatch_to_first_semantic_us,
            agent_id: started.agent_id,
            agent_prompt_id: report.agent_prompt_id.clone(),
            retry: tau_proto::ProviderRetryPlan {
                incomplete_thinking: class == RetryClass::IncompleteThinking,
                episode_id,
                successor_agent_prompt_id: successor,
                failed_attempts: cadence.attempts,
                previous_delay_millis: cadence.previous,
                current_delay_millis: cadence.current,
                category: report.category,
                delay_millis,
                not_before_unix_millis: now_millis.saturating_add(delay_millis),
            },
            error: report.error,
            usage: report.usage,
            estimated_api_cost_rates: rates,
            estimated_api_cost_increment: increment,
            backend: report.backend,
            provider_response_id: report.provider_response_id,
            ws_pool_delta: report.ws_pool_delta,
        };
        self.publish_event_for_agent_with_completion(
            &cid,
            None,
            Event::ProviderAttemptFailed(failed),
            Some(AgentPublishCompletion::ProviderAttemptFailed {
                agent_prompt_id: report.agent_prompt_id,
            }),
            false,
        );
    }

    /// Exhaustion is a terminal operation outcome, not another retry
    /// obligation.
    fn finish_exhausted_provider_attempt(
        &mut self,
        source: &tau_proto::ConnectionId,
        report: tau_proto::ProviderAttemptFailedReport,
        originator: tau_proto::PromptOriginator,
        attempt: tau_proto::ProviderAttempt,
        admitted_terminal_owner: Option<AgentId>,
    ) {
        let terminal = Self::failed_attempt_terminal(report, originator, attempt);
        self.process_provider_response_finished_report(source, terminal, admitted_terminal_owner);
    }

    /// Shapes accounting-only failure data without admitting assistant content.
    fn failed_attempt_terminal(
        report: tau_proto::ProviderAttemptFailedReport,
        originator: tau_proto::PromptOriginator,
        attempt: tau_proto::ProviderAttempt,
    ) -> ProviderResponseFinished {
        let incomplete = retry_class(report.category, report.incomplete_thinking)
            == RetryClass::IncompleteThinking;
        let (error, failure_kind) = if incomplete {
            (
                RetryClass::IncompleteThinking.public_reason(),
                tau_proto::ProviderFailureKind::Unknown,
            )
        } else {
            (
                "provider retry budget exhausted during standalone compaction",
                tau_proto::ProviderFailureKind::TransientCompactionExhausted,
            )
        };
        tau_proto::ProviderResponseFinishedReport {
            dispatch_to_first_semantic_us: report.dispatch_to_first_semantic_us,
            compaction_input_bytes: None,
            agent_prompt_id: report.agent_prompt_id,
            agent_id: report.agent_id,
            output_items: Vec::new(),
            stop_reason: tau_proto::ProviderStopReason::Error,
            error: Some(error.to_owned()),
            failure_kind: Some(failure_kind),
            error_category: incomplete
                .then_some(tau_proto::ProviderErrorCategory::IncompleteThinking),
            context_limit_telemetry: None,
            recovery_disposition: Default::default(),
            output_length_disposition: Default::default(),
            provider_attempt: attempt,
            automatic_compaction_decision: None,
            originator,
            usage: report.usage,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: report.backend,
            provider_response_id: report.provider_response_id,
            ws_pool_delta: report.ws_pool_delta,
        }
        .into_canonical(tau_proto::FinalStatusDisposition::Accepted)
    }
}
