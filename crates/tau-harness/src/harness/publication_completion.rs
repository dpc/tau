//! Owns post-commit publication completion, retained retries, and durability
//! classification.
//!
//! This boundary preserves the publication and recovery contracts governed by
//! `GATE-persistence-and-extension-interface-change-approval`.

use super::compaction_runtime_state::SuppressedStart;
use super::interception::{OwnedPublication, OwnedPublicationBranch, OwnedPublicationRetryPolicy};
use super::prompt_materialization_timing::PromptMaterializationTiming;
use super::prompt_runtime_state::UncertainSupersessionPhase;
use super::start_coordinator::StartPhase;
use super::tool_runtime::PromptFoldDisposition;
use super::*;
use crate::agent::PendingPromptSource;

/// Exact persistence failure scope consumed by startup targeting.
#[derive(Clone, Debug)]
pub(super) enum StartPersistenceFailureScope {
    /// The shared owner exited.
    OwnerExit {
        /// Process-unique owner identity whose leases were invalidated.
        owner_epoch: u64,
    },
    /// One prepared agent stream failed terminally.
    Agent {
        /// Affected agent stream.
        agent_id: tau_proto::AgentId,
        /// Process-unique owner identity that reported the stream failure.
        owner_epoch: u64,
        /// Exact prepared stream generation.
        generation: u64,
    },
}

impl Harness {
    /// Finalize the owner once the committed failure has no live successor.
    pub(super) fn settle_final_compaction_failure(
        &mut self,
        failed: &tau_proto::AgentStandaloneCompactionFailed,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        self.retire_failed_compaction_retry(failed);
        if let Some(successor) = local_summary_continuation::reserved_successor(failed) {
            self.prompt_coordination
                .compaction_runtime
                .remove_suppressed_start(failed.agent_id.clone(), successor.clone());
        }
        self.prompt_coordination
            .compaction_runtime
            .remove_ui_start(failed.agent_id.clone(), failed.transaction_id.clone());
        if let Some(pending) = self
            .prompt_coordination
            .compaction_runtime
            .take_model_tool_start(failed.agent_id.clone(), failed.transaction_id.clone())
        {
            let self_request = pending.caller_agent_id == pending.target_agent_id;
            if self_request {
                let prompt =
                    self_compaction_terminal_pending_prompt(tau_proto::SelfCompactionTerminal {
                        request_id: pending.request_id.clone(),
                        tool_call_id: pending.call_id.clone(),
                        transaction_id: Some(failed.transaction_id.clone()),
                        outcome: tau_proto::SelfCompactionTerminalOutcome::Failed {
                            reason: failed.reason,
                        },
                    });
                let call_id = pending.call_id.clone();
                self.finish_prebuilt_internal_tool_error_with_mode(
                    ToolError {
                        captured_output: None,
                        presentation: Default::default(),
                        call_id: pending.call_id,
                        tool_name: pending.tool_name,
                        tool_type: tau_proto::ToolType::Function,
                        message: standalone_compaction_failure_message(failed.reason).to_owned(),
                        details: None,
                        display: None,
                        originator: PromptOriginator::User,
                    },
                    BackgroundCompletionPromptMode::DoNotQueue,
                );

                if let Some(cid) =
                    self.runtime_agent_id_for_target_agent(Some(pending.caller_agent_id.as_str()))
                {
                    self.consume_wait_background_completion(&cid, &call_id);
                    if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                        agent.dispatch.pending_prompts.push_back(prompt);
                    }
                }
            } else {
                self.finish_manual_compaction_tool_with_error(
                    pending.call_id,
                    pending.tool_name,
                    standalone_compaction_failure_message(failed.reason),
                    false,
                );
            }
        }
        self.prompt_coordination
            .compaction_runtime
            .remove_suppressed_start(failed.agent_id.clone(), failed.transaction_id.clone());
        if let Some(cid) = self.runtime_agent_id_for_target_agent(Some(failed.agent_id.as_str())) {
            self.retire_retained_compaction_outcome(&cid, &failed.agent_id, &failed.transaction_id);
            self.retire_reactive_compaction_watch_state(&cid, &failed.transaction_id);
            let failed_prompt_id =
                self.agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .and_then(|agent| {
                        agent.dispatch.in_flight_prompt.clone().or_else(|| {
                            match &agent.dispatch.activation_dispatch {
                        path_crate_agent::ActivationDispatchState::ContextRecoveryClaimPending {
                            checkpoint,
                            ..
                        } => Some(checkpoint.agent_prompt_id.clone()),
                        _ => None,
                    }
                        })
                    });
            let suppress_provider_watch = failed_prompt_id.as_ref().is_some_and(|prompt_id| {
                self.prompt_coordination
                    .compaction_runtime
                    .silent_failure_prompts
                    .remove(prompt_id)
            });
            let cancelled_status_owner = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .and_then(|agent| match &agent.dispatch.activation_dispatch {
                    path_crate_agent::ActivationDispatchState::Running {
                        id,
                        active_attempt_id: compact_prompt_id,
                        ..
                    } if id == &failed.transaction_id
                        || self
                            .session_runtime
                            .agent_store
                            .agent(failed.agent_id.as_str())
                            .and_then(|tree| {
                                tree.standalone_compaction_start(&failed.transaction_id)
                            })
                            .is_some_and(|started| started.supersedes.as_ref() == Some(id)) =>
                    {
                        Some((compact_prompt_id.clone(), agent.turn.turn_generation))
                    }
                    _ => None,
                });
            // A canonical rejection can exhaust its prefix or lose its
            // reservation on navigation. Its recorded failure reason stays
            // intact, but the exact attempt still owns the UI cancellation.
            let cancelled = failed.reason
                == tau_proto::StandaloneCompactionFailureReason::Cancelled
                || cancelled_status_owner.as_ref().is_some_and(|(prompt, _)| {
                    self.agent_runtime
                        .agent_registry
                        .agents
                        .get(&cid)
                        .and_then(|agent| agent.dispatch.pending_cancel.as_ref())
                        .and_then(|cancel| cancel.agent_prompt_id.as_ref())
                        == Some(prompt)
                });
            // A parked standalone retry has no in-flight prompt and no
            // AgentPromptTerminated reaction. The transaction settles it.
            if cancelled
                && failed_prompt_id.is_none()
                && cancelled_status_owner.is_some()
                && self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .is_some_and(|agent| !agent.dispatch.terminating)
            {
                self.invalidate_working_status_after_unsuccessful_terminal(&cid);
            }
            if (cancelled || local_summary_continuation::reserved_successor(failed).is_some())
                && let Some((compact_prompt_id, turn_generation)) = cancelled_status_owner
                && let Some(public_id) = self.ensure_agent_id_for_agent(&cid)
                && self
                    .agent_runtime
                    .agent_watch
                    .provider_status
                    .get(public_id.as_str())
                    .is_some_and(|status| {
                        status.turn_generation == turn_generation
                            && (status.agent_prompt_id == compact_prompt_id
                                || matches!(
                                    status.state,
                                    tau_proto::AgentWatchProviderState::RecoveringContext { .. }
                                ))
                    })
            {
                self.agent_runtime
                    .agent_watch
                    .provider_status
                    .remove(public_id.as_str());
            }
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.dispatch.activation_dispatch =
                    path_crate_agent::ActivationDispatchState::None;
                agent.dispatch.in_flight_prompt = None;
                if cancelled {
                    // A canceled pre-inference summary must not leave its UI
                    // correlation for a later, unrelated activation.
                    agent.dispatch.next_prompt = None;
                    agent.dispatch.pending_cancel = None;
                }
            }
            if !cancelled && self.complete_failed_compaction_side_conversation(&cid, source) {
                return;
            }
            if suppress_provider_watch {
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                    agent.turn.turn_state = AgentTurnState::Idle;
                    agent.turn.published_runtime_state = tau_proto::AgentRuntimeState::Idle;
                }
            } else {
                self.set_agent_turn_state(&cid, AgentTurnState::Idle);
            }
            let has_terminal_continuation = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| {
                    agent
                        .dispatch
                        .pending_prompts
                        .iter()
                        .any(PendingPrompt::is_self_compaction_terminal)
                });
            if has_terminal_continuation {
                self.fold_pending_prompts_as_steered(&cid);
                self.dispatch_prompt_after_publish_idle(&cid);
            }
            self.try_start_queued_ui_compaction(&cid);
            self.try_advance_queue();
        }
    }

    /// Retires a competing precommit outcome only after this transaction has a
    /// canonical outcome. Rejected cancellation must keep its owed publication.
    fn retire_retained_compaction_outcome(
        &mut self,
        cid: &AgentId,
        agent_id: &tau_proto::AgentId,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) {
        let pending = &mut self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions;
        if pending
            .get(cid)
            .is_some_and(|retained| retained.matches_compaction_outcome(agent_id, transaction_id))
        {
            pending.remove(cid);
        }
    }

    /// Drains content-free persistence diagnostics and retries exact retained
    /// runtime publication owners only after worker capacity returns.
    pub(super) fn observe_semantic_persistence_progress(&mut self) {
        let Some(owner) = self.session_runtime.persistence_owner.as_ref() else {
            return;
        };
        let owner_epoch = owner.owner_epoch();
        let status = owner.drain_operational_status();
        let mut start_failures = Vec::new();
        for failure in &status.failures {
            if failure.kind() == tau_core::PersistenceFailureKind::WorkerExit {
                start_failures.push(StartPersistenceFailureScope::OwnerExit { owner_epoch });
            } else if matches!(
                failure.kind(),
                tau_core::PersistenceFailureKind::Collision
                    | tau_core::PersistenceFailureKind::GenerationFailed
                    | tau_core::PersistenceFailureKind::Rollback
            ) && let (Some(tau_core::StreamIdentity::Agent(agent_id)), Some(generation)) =
                (failure.stream(), failure.generation())
            {
                start_failures.push(StartPersistenceFailureScope::Agent {
                    agent_id: agent_id.clone(),
                    owner_epoch,
                    generation: generation.get(),
                });
            }
        }
        self.fail_start_operations_for_persistence(start_failures);
        for kind in [
            tau_core::PersistenceFailureKind::Open,
            tau_core::PersistenceFailureKind::Lock,
            tau_core::PersistenceFailureKind::Write,
            tau_core::PersistenceFailureKind::Rollback,
            tau_core::PersistenceFailureKind::Collision,
            tau_core::PersistenceFailureKind::GenerationFailed,
            tau_core::PersistenceFailureKind::Sync,
            tau_core::PersistenceFailureKind::TimerClock,
            tau_core::PersistenceFailureKind::WorkerExit,
        ] {
            let count = status
                .failures
                .iter()
                .filter(|failure| failure.kind() == kind)
                .count();
            if count != 0 {
                tracing::warn!(
                    target: "tau_harness::semantic_persistence",
                    failure = ?kind,
                    count,
                    frames = status.usage.frames,
                    bytes = status.usage.bytes,
                    streams = status.usage.streams,
                    "semantic persistence worker failure"
                );
            }
        }
        if let Some(pressure) = status.capacity_full {
            tracing::warn!(
                target: "tau_harness::semantic_persistence",
                reason = ?pressure.limit,
                frames = pressure.usage.frames,
                bytes = pressure.usage.bytes,
                streams = pressure.usage.streams,
                "semantic persistence capacity is full"
            );
        }
        if let Some(usage) = status.recovered {
            tracing::info!(
                target: "tau_harness::semantic_persistence",
                frames = usage.frames,
                bytes = usage.bytes,
                streams = usage.streams,
                "semantic persistence capacity recovered; retrying retained publications"
            );
            self.retry_pending_outer_turn_finishes();
            self.handle_publication_capacity_ready();
        }
        if let Some(usage) = status.drained {
            tracing::info!(
                target: "tau_harness::semantic_persistence",
                frames = usage.frames,
                bytes = usage.bytes,
                streams = usage.streams,
                "semantic persistence accepted-frame FIFO drained after recovery"
            );
        }
        self.evict_eligible_history();
        self.retry_compaction_recall_frontiers();
    }

    /// Wake every publication owner retained by temporary admission pressure.
    pub(super) fn handle_publication_capacity_ready(&mut self) {
        self.wake_retained_start();
        self.resume_capacity_blocked_provider_retries();
        if self.session_runtime.retry_timer_presets
            && let Some(main) = self.main_agent_id().cloned()
        {
            self.publish_pending_timer_presets(&main);
        }
        self.retry_capacity_rejected_discovery_installs();
        self.retry_retained_ui_boundary_facts();
        if !self
            .runtime_io
            .publication
            .capacity_rejected_activations
            .is_empty()
        {
            self.retry_capacity_rejected_activations();
        }
        self.retry_retained_start_terminals();
        let pending_cancels = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .filter_map(|(cid, agent)| agent.dispatch.pending_cancel.as_ref().map(|_| cid.clone()))
            .collect::<Vec<_>>();
        for cid in pending_cancels {
            self.apply_pending_cancel_for_agent(&cid);
        }
        self.retry_retained_agent_publications();
        self.retry_archive_locators();
    }

    fn retry_retained_agent_publications(&mut self) {
        let retained = self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .keys()
            .cloned()
            .chain(self.retained_tool_terminal_agents())
            .collect::<HashSet<_>>();
        for cid in retained {
            self.retry_pending_agent_publish_completion(&cid);
        }
        self.retry_pending_standalone_accounting_publications();
        self.retry_pending_standalone_inference_checkpoints();
    }

    /// Terminalize only starts owned by the exact failed persistence scope.
    pub(super) fn fail_start_operations_for_persistence(
        &mut self,
        failures: impl IntoIterator<Item = StartPersistenceFailureScope>,
    ) {
        let coordinator = &self.agent_runtime.agent_registry.start_coordinator;
        let mut failed_starts = Vec::new();
        for failure in failures {
            match failure {
                StartPersistenceFailureScope::OwnerExit { owner_epoch } => {
                    failed_starts.extend(coordinator.operations.iter().filter_map(
                        |(start_id, operation)| {
                            (operation.uses_persistence_owner
                                && operation.persistence_owner_epoch == Some(owner_epoch)
                                && operation.session_generation
                                    == self.session_runtime.current_session_generation)
                                .then_some(*start_id)
                        },
                    ));
                }
                StartPersistenceFailureScope::Agent {
                    agent_id,
                    owner_epoch,
                    generation,
                } => {
                    let Some(start_id) = coordinator.agents.get(&agent_id).copied() else {
                        continue;
                    };
                    if coordinator
                        .operations
                        .get(&start_id)
                        .is_some_and(|operation| {
                            operation.uses_persistence_owner
                                && operation.persistence_owner_epoch == Some(owner_epoch)
                                && operation.session_generation
                                    == self.session_runtime.current_session_generation
                                && operation.persistence_generation == Some(generation)
                        })
                    {
                        failed_starts.push(start_id);
                    }
                }
            }
        }
        failed_starts.sort_unstable();
        failed_starts.dedup();
        for start_id in failed_starts {
            let preaccept = self
                .agent_runtime
                .agent_registry
                .start_coordinator
                .operations
                .get(&start_id)
                .is_some_and(|operation| operation.phase == StartPhase::AwaitAcceptedCommit);
            if preaccept {
                self.abort_preaccept_start(start_id, tau_proto::AgentStartFailure::CreationWorker);
            } else {
                self.begin_start_failure(start_id, tau_proto::AgentStartFailure::CreationWorker);
            }
        }
    }

    /// Retries only activation owners retained by a prior capacity rejection.
    pub(super) fn retry_capacity_rejected_activations(&mut self) {
        let mut rejected = self
            .runtime_io
            .publication
            .capacity_rejected_activations
            .keys()
            .cloned()
            .collect::<HashSet<_>>();
        rejected.retain(|cid| self.retain_current_capacity_rejection(cid));
        self.retry_capacity_ready_agents(rejected);
    }

    // Rollback sets a synthetic replay flag to retry this exact activation.
    // Retire both together; branch wakes and continuation owners stand alone.
    fn retain_current_capacity_rejection(&mut self, cid: &AgentId) -> bool {
        let Some(owner) = self
            .runtime_io
            .publication
            .capacity_rejected_activations
            .get(cid)
        else {
            return false;
        };
        if self.capacity_rejected_activation_is_current(cid, owner) {
            return true;
        }
        self.runtime_io
            .publication
            .capacity_rejected_activations
            .remove(cid);
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.pending_replay_activation = false;
        }
        false
    }

    /// Ignore stale terminal wakeups after a competing retry, unload, or branch
    /// switch.
    pub(super) fn recheck_released_checkpoint(
        &mut self,
        cid: &AgentId,
        incarnation: u64,
        prompt_id: &tau_proto::AgentPromptId,
    ) {
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.identity.runtime_incarnation == incarnation)
            && self
                .runtime_io
                .publication
                .capacity_rejected_activations
                .get(cid)
                .is_some_and(|owner| {
                    &owner.agent_prompt_id == prompt_id
                        && self.capacity_rejected_activation_is_current(cid, owner)
                })
        {
            self.retry_capacity_ready_agents(HashSet::from([cid.clone()]));
        }
    }

    fn retry_capacity_ready_agents(&mut self, mut rejected: HashSet<AgentId>) {
        // The retry may re-plan with newly folded input. Its eventual commit,
        // not this capacity edge, acknowledges covered branch work.
        if let Some(attempted) = self.try_advance_capacity_rejected_agents(&rejected) {
            rejected.remove(&attempted);
        }
        self.drain_deferred_publishes();
        self.drain_capacity_rejected_idle_dispatches(&rejected);
    }

    /// Validates the exact retained ordinary owner before any retry folds
    /// input.
    pub(super) fn capacity_rejected_activation_is_current(
        &self,
        cid: &AgentId,
        owner: &tau_proto::AgentInferenceDispatchStarted,
    ) -> bool {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| {
                let through = agent
                    .identity
                    .head
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                let continuation = match &agent.turn.output_length_continuation {
                    path_crate_agent::OutputLengthContinuationState::OwnerReady(dispatch) => {
                        Some(&dispatch.plan.owner)
                    }
                    _ => None,
                };
                agent.identity.agent_id.as_ref() == Some(&owner.agent_id)
                    && owner.transaction_id.is_none()
                    && through == owner.through
                    && continuation == owner.output_length_continuation.as_ref()
                    && self
                        .select_inference_dispatch(cid, Some(owner.activation_cut))
                        .is_ok_and(|selection| {
                            owner.model == selection.model
                                && owner.operation == selection.operation
                                && owner.activation_cut == selection.activation_cut
                        })
            })
    }

    /// Publishes one documented owed compaction fact with its exact semantic
    /// parent retained across append rejection.
    pub(super) fn publish_owed_compaction_fact(
        &mut self,
        cid: &AgentId,
        batch_parent: tau_proto::AgentHead,
        event: Event,
    ) {
        self.publish_event_for_agent_with_completion(
            cid,
            None,
            event,
            Some(AgentPublishCompletion::OwedCompactionFact {
                batch_parent,
                finished_prompt_to_clear: None,
            }),
            false,
        );
    }

    /// Preserve provider accounting but discard every uncommitted output and
    /// continuation effect when cancellation wins admission.
    fn mark_provider_response_cancelled(response: &mut ProviderResponseFinished) {
        response.final_status_disposition = tau_proto::FinalStatusDisposition::Accepted;
        response.stop_reason = ProviderStopReason::Error;
        response.error = Some("cancelled".to_owned());
        response.failure_kind = None;
        response.output_items.clear();
        response.streamed_tool_items.clear();
        response.full_tool_call_displays.clear();
        response.accepted_trailer_text.clear();
        response.recovery_disposition = tau_proto::ContextRecoveryDisposition::None;
        if let Some(telemetry) = response.context_limit_telemetry.as_mut() {
            telemetry.recovery_eligible = false;
            telemetry.action = tau_proto::ContextLimitAction::Terminal;
        }
    }

    /// Discard the provisional continuation and install the canceled reducer
    /// before admission. Full retries retain the rewritten event and
    /// completion.
    fn cancel_provider_completion(
        &mut self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        completion: &mut AgentPublishCompletion,
    ) -> bool {
        let (batch_parent, cancellation) = match completion {
            AgentPublishCompletion::GatedFinal {
                batch_parent,
                cancellation,
                disposition,
                response_trailers,
                trailer_admission,
            } => {
                response_trailers.clear();
                if trailer_admission
                    .take()
                    .is_some_and(|admission| admission.size_choice.is_some())
                {
                    self.provider_runtime
                        .cache_residency
                        .drop_prompt(&response.agent_prompt_id);
                }
                Self::mark_provider_response_cancelled(response);
                let Some(plan) = cancellation.take() else {
                    // Already final: keep its existing policy and accounting.
                    if let GatedFinalDisposition::Accept { terminal } = disposition {
                        terminal.response = response.clone();
                        terminal.tool_effect = CommittedOutputLengthToolEffect::None;
                    }
                    return true;
                };
                (*batch_parent, plan)
            }
            AgentPublishCompletion::OutputLengthContinuation {
                batch_parent,
                cancellation,
                ..
            } => {
                let (
                    Some(plan),
                    tau_proto::OutputLengthDisposition::ContinuationPlanned {
                        successor_agent_prompt_id,
                        ..
                    },
                ) = (cancellation.take(), &response.output_length_disposition)
                else {
                    return false;
                };
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
                    && let path_crate_agent::OutputLengthContinuationState::Planned(current) =
                        &agent.turn.output_length_continuation
                    && current.owner.source_agent_prompt_id == response.agent_prompt_id
                    && &current.agent_prompt_id == successor_agent_prompt_id
                {
                    agent.turn.output_length_continuation = Default::default();
                }
                response.output_length_disposition = tau_proto::OutputLengthDisposition::None;
                Self::mark_provider_response_cancelled(response);
                (*batch_parent, plan)
            }
            _ => return false,
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.turn.terminal_status_was_available = cancellation.status_was_available;
        }
        response.automatic_compaction_decision = cancellation.automatic.decision.clone();
        self.apply_automatic_compaction_preparation(cid, cancellation.automatic);
        *completion = AgentPublishCompletion::GatedFinal {
            batch_parent,
            response_trailers: Vec::new(),
            trailer_admission: None,
            cancellation: None,
            disposition: GatedFinalDisposition::Accept {
                terminal: Box::new(CommittedGatedFinal {
                    response: response.clone(),
                    input_tokens: response
                        .usage
                        .as_ref()
                        .map(|usage| usage.prompt_sent_tokens),
                    context_size_alerts: Default::default(),
                    is_non_tool_ext_query: cancellation.is_non_tool_ext_query,
                    source: cancellation.source,
                    tool_effect: CommittedOutputLengthToolEffect::None,
                    reducer: CommittedGatedFinalReducer::Shared,
                }),
            },
        };
        true
    }

    /// Lets a cancellation accepted before terminal write-complete own the one
    /// canonical prompt terminal, regardless of the response queued first.
    pub(super) fn arbitrate_prompt_terminal_cancellation(
        &mut self,
        event: &mut Event,
        sync: &mut Option<ConversationHeadSync>,
    ) {
        // A retry termination may be approved but still awaiting admission.
        // Navigation can abandon that branch in the meantime. Retire the debt
        // without minting a decision on a now-unselected owner.
        if let Event::AgentPromptTerminated(terminal) = event
            && terminal.automatic_compaction_decision.is_some()
            && let Some(tree) = self
                .session_runtime
                .agent_store
                .agent(terminal.agent_id.as_str())
            && tree
                .provider_retry_checkpoint(&terminal.agent_prompt_id)
                .is_some()
            && tree
                .pending_inference_retry()
                .is_none_or(|failed| failed.agent_prompt_id != terminal.agent_prompt_id)
        {
            terminal.automatic_compaction_decision = None;
        }
        if let Event::AgentStandaloneCompactionFailed(failed) = event {
            let cancellation_owns_failure = self
                .runtime_agent_id_for_target_agent(Some(failed.agent_id.as_str()))
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(&cid))
                .is_some_and(|agent| {
                    agent.dispatch.pending_cancel.is_some()
                        && matches!(
                            &agent.dispatch.activation_dispatch,
                            path_crate_agent::ActivationDispatchState::ContextRecoveryClaimPending {
                                transaction_id,
                                ..
                            } if transaction_id == &failed.transaction_id
                        )
                });
            if cancellation_owns_failure {
                failed.reason = tau_proto::StandaloneCompactionFailureReason::Cancelled;
            }
            return;
        }
        let Event::ProviderResponseFinished(response) = event else {
            return;
        };
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(response.agent_id.as_str()))
        else {
            return;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(&cid) else {
            return;
        };
        if agent
            .dispatch
            .pending_cancel
            .as_ref()
            .and_then(|pending| pending.agent_prompt_id.as_ref())
            != Some(&response.agent_prompt_id)
        {
            return;
        }
        // A dormant pre-start failure owes its own finish. Rewriting it
        // to Cancelled would strand that repair after the terminal commits.
        if matches!(
            sync.as_ref().and_then(|sync| sync.completion()),
            Some(AgentPublishCompletion::OutputLengthDormantRepair {
                step: DormantOutputLengthCompletion::Terminal { .. },
                ..
            })
        ) {
            return;
        }
        let output_length_owner = match &agent.turn.output_length_continuation {
            path_crate_agent::OutputLengthContinuationState::Active(continuation)
                if continuation.plan.agent_prompt_id == response.agent_prompt_id =>
            {
                Some(&continuation.plan.owner)
            }
            _ => None,
        };
        if let Some(owner) = output_length_owner
            && response.recovery_disposition.plans_compaction()
            && response.output_length_disposition == tau_proto::OutputLengthDisposition::None
        {
            response.output_length_disposition =
                tau_proto::OutputLengthDisposition::ContinuationTerminal {
                    outer_turn_id: owner.outer_turn_id.clone(),
                    source_agent_prompt_id: owner.source_agent_prompt_id.clone(),
                    ordinal: owner.ordinal,
                    outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                    outer_turn_finish_owed: true,
                };
        }
        let output_length_terminal = matches!(
            response.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationTerminal { .. }
        );
        if output_length_terminal && output_length_owner.is_none() {
            return;
        }
        if let Some(sync) = sync.as_mut()
            && let Some(PostCommitContinuation::AgentPublish(completion)) =
                sync.continuation.as_mut()
            && self.cancel_provider_completion(&cid, response, completion)
        {
            sync.notify_watchers = false;
        } else if output_length_terminal {
            Self::mark_provider_response_cancelled(response);
        }
        let tau_proto::OutputLengthDisposition::ContinuationTerminal {
            outcome,
            outer_turn_finish_owed,
            ..
        } = &mut response.output_length_disposition
        else {
            return;
        };
        *outcome = tau_proto::OutputLengthContinuationOutcome::Cancelled;
        *outer_turn_finish_owed = true;
        self.prompt_coordination
            .prompt_runtime
            .local_route_failures
            .remove(&response.agent_prompt_id);
        let batch_parent = sync.as_ref().and_then(|sync| {
            let completion = sync.completion()?;
            match completion {
                AgentPublishCompletion::GatedFinal { batch_parent, .. }
                | AgentPublishCompletion::OutputLengthContinuation { batch_parent, .. }
                | AgentPublishCompletion::OutputLengthPreDeliveryFailure { batch_parent, .. } => {
                    Some(*batch_parent)
                }
                AgentPublishCompletion::ReactiveContextRecovery { reducer, .. } => {
                    Some(reducer.checkpoint.through)
                }
                AgentPublishCompletion::UncertainSupersession { .. }
                | AgentPublishCompletion::ProviderAttemptFailed { .. }
                | AgentPublishCompletion::ExecFinal { .. }
                | AgentPublishCompletion::ToolTerminal { .. }
                | AgentPublishCompletion::SubmittedPrompt { .. }
                | AgentPublishCompletion::InitialPromptSubmission { .. }
                | AgentPublishCompletion::InlineCompactionDispatch { .. }
                | AgentPublishCompletion::OutputLengthSteer { .. }
                | AgentPublishCompletion::OutputLengthDormantRepair { .. }
                | AgentPublishCompletion::ReactiveContextRecoveryStart { .. }
                | AgentPublishCompletion::StandaloneContextRejection { .. }
                | AgentPublishCompletion::LocalDispatchFailure { .. }
                | AgentPublishCompletion::OwedCompactionFact { .. }
                | AgentPublishCompletion::StandaloneExecutionAccounting { .. }
                | AgentPublishCompletion::RollingCompactionStart
                | AgentPublishCompletion::OrdinarySteer { .. }
                | AgentPublishCompletion::StandaloneContinuation { .. } => None,
            }
        });
        if let (Some(sync), Some(batch_parent)) = (sync.as_mut(), batch_parent) {
            sync.suppress_activation_dispatch = true;
            self.runtime_io
                .publication
                .idle_dispatches
                .retain(|dispatch| dispatch.cid != sync.cid);
            sync.continuation = Some(PostCommitContinuation::AgentPublish(Box::new(
                AgentPublishCompletion::OutputLengthContinuation {
                    cancellation: None,
                    batch_parent,
                    reducer: CommittedOutputLengthContinuation {
                        response: Box::new(response.clone()),
                        assistant_text: None,
                    },
                },
            )));
        }
    }

    /// Whether one provider terminal for this prompt already owns publication.
    pub(super) fn provider_terminal_publication_pending(
        &self,
        cid: &AgentId,
        agent_prompt_id: &tau_proto::AgentPromptId,
    ) -> bool {
        let matches_canonical_prompt = |event: &Event| {
            if let Event::ProviderAttemptFailed(failed) = event {
                return &failed.agent_prompt_id == agent_prompt_id;
            }
            matches!(
                event,
                Event::ProviderResponseFinished(response)
                    if &response.agent_prompt_id == agent_prompt_id && !response.interrupted_retry
            )
        };
        self.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                matches_canonical_prompt(&pending.event)
                    || matches!(
                        &pending.event,
                        Event::ProviderResponseFinishedReported(response)
                            if &response.agent_prompt_id == agent_prompt_id
                                && pending.provider_terminal_owner_matches(cid, agent_prompt_id)
                    )
                    || matches!(&pending.event, Event::ProviderAttemptFailedReported(failed)
                        if &failed.agent_prompt_id == agent_prompt_id
                            && pending.provider_terminal_owner_matches(cid, agent_prompt_id))
            })
            || self.runtime_io.publication.deferred.iter().any(|pending| {
                matches_canonical_prompt(pending.event())
                    || matches!(
                        pending.event(),
                        Event::ProviderResponseFinishedReported(response)
                            if &response.agent_prompt_id == agent_prompt_id
                                && pending.provider_terminal_owner_matches(cid, agent_prompt_id)
                    )
                    || matches!(pending.event(), Event::ProviderAttemptFailedReported(failed)
                        if &failed.agent_prompt_id == agent_prompt_id
                            && pending.provider_terminal_owner_matches(cid, agent_prompt_id))
            })
            || self
                .prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .get(cid)
                .is_some_and(|completion| completion.owns_provider_terminal(agent_prompt_id))
    }

    /// Return the exact prompt id of a provider terminal publication owned by
    /// this agent, if one is currently parked or retained.
    pub(super) fn pending_provider_terminal_prompt_id(
        &self,
        cid: &AgentId,
    ) -> Option<AgentPromptId> {
        let agent_id = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)?
            .identity
            .agent_id
            .as_deref()?;
        let from_canonical_event = |event: &Event| match event {
            Event::ProviderResponseFinished(response) if response.agent_id.as_str() == agent_id => {
                Some(response.agent_prompt_id.clone())
            }
            Event::ProviderAttemptFailed(failed) if failed.agent_id.as_str() == agent_id => {
                Some(failed.agent_prompt_id.clone())
            }
            _ => None,
        };
        self.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .and_then(|pending| {
                from_canonical_event(&pending.event).or_else(|| match &pending.event {
                    Event::ProviderResponseFinishedReported(response)
                        if pending
                            .provider_terminal_owner_matches(cid, &response.agent_prompt_id) =>
                    {
                        Some(response.agent_prompt_id.clone())
                    }
                    Event::ProviderAttemptFailedReported(failed)
                        if pending
                            .provider_terminal_owner_matches(cid, &failed.agent_prompt_id) =>
                    {
                        Some(failed.agent_prompt_id.clone())
                    }
                    _ => None,
                })
            })
            .or_else(|| {
                self.runtime_io
                    .publication
                    .deferred
                    .iter()
                    .find_map(|pending| {
                        from_canonical_event(pending.event()).or_else(|| match pending.event() {
                            Event::ProviderResponseFinishedReported(response)
                                if pending.provider_terminal_owner_matches(
                                    cid,
                                    &response.agent_prompt_id,
                                ) =>
                            {
                                Some(response.agent_prompt_id.clone())
                            }
                            Event::ProviderAttemptFailedReported(failed)
                                if pending.provider_terminal_owner_matches(
                                    cid,
                                    &failed.agent_prompt_id,
                                ) =>
                            {
                                Some(failed.agent_prompt_id.clone())
                            }
                            _ => None,
                        })
                    })
            })
            .or_else(|| {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .get(cid)
                    .and_then(RetainedAgentPublish::provider_terminal_prompt_id)
                    .cloned()
            })
    }

    /// Restore a claimed wait when its canonical preemption terminal did not
    /// cross the semantic append boundary.
    pub(super) fn rollback_failed_wait_compaction_terminal(&mut self, event: &Event) -> bool {
        let Event::ToolCancelled(cancelled) = event else {
            return false;
        };
        let Some(cid) = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(&cancelled.call_id)
            .cloned()
        else {
            return false;
        };
        let Some(pending) = self
            .prompt_coordination
            .compaction_runtime
            .pending_ui_after_wait
            .get(&cid)
        else {
            return false;
        };
        if pending.wait_call_id != cancelled.call_id {
            return false;
        }
        self.reject_pending_ui_compaction(&cid);
        self.tool_routing
            .tool_runtime
            .pending_terminal_observations
            .remove(&cancelled.call_id);
        self.rollback_manual_compaction_wait_claim(&cid, &cancelled.call_id);
        self.process_input_wait_deadlines(Instant::now());
        true
    }

    /// Drop the cancellation continuation. A separately accepted standalone UI
    /// intent remains owed; an inline-only intent has no durable request.
    pub(super) fn reject_pending_ui_compaction(&mut self, cid: &AgentId) {
        self.prompt_coordination
            .compaction_runtime
            .pending_ui_after_wait
            .remove(cid);
    }

    /// Require an exact live `AwaitingCheckpoint` owner for every delayed
    /// inference checkpoint before it can append.
    pub(super) fn synchronized_inference_checkpoint_has_live_owner(
        &self,
        event: &Event,
        sync: Option<&ConversationHeadSync>,
    ) -> bool {
        let Event::AgentInferenceDispatchStarted(started) = event else {
            return true;
        };
        let Some(sync) = sync else {
            return true;
        };
        if matches!(
            sync.completion(),
            Some(AgentPublishCompletion::OutputLengthDormantRepair { .. })
        ) {
            return true;
        }
        // The exit result can commit before an already queued checkpoint.
        // Keep its durable activation unconsumed for the next harness.
        if self.agent_shutdown_requested()
            || sync.session_generation != self.session_runtime.current_session_generation
        {
            return false;
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(&sync.cid) else {
            return false;
        };
        if agent.dispatch.terminating
            || agent.identity.session_id != self.session_runtime.current_session_id
            || agent.identity.agent_id.as_deref() != Some(started.agent_id.as_str())
            || sync
                .agent_id
                .as_ref()
                .is_some_and(|agent_id| agent_id != &started.agent_id)
        {
            return false;
        }
        let path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
            owner,
            agent_prompt_id,
            through,
            dispatch,
            ..
        } = &agent.dispatch.activation_dispatch
        else {
            return false;
        };
        owner.transaction_id() == started.transaction_id.as_ref()
            && agent_prompt_id == &started.agent_prompt_id
            && through == &started.through
            && started.model == dispatch.model
            && started.operation == dispatch.operation
            && started.activation_cut == dispatch.activation_cut
    }

    /// Validate a delayed activation successor against the selected branch
    /// immediately before durable persistence.
    pub(super) fn activation_successor_matches_selected_head(&self, event: &Event) -> bool {
        let (agent_id, through) = match event {
            Event::AgentInferenceDispatchStarted(started)
                if self
                    .runtime_agent_id_for_target_agent(Some(started.agent_id.as_str()))
                    .and_then(|cid| self.agent_runtime.agent_registry.agents.get(&cid))
                    .is_some_and(|agent| {
                        matches!(
                            agent.dispatch.activation_dispatch,
                            crate::agent::ActivationDispatchState::AwaitingCheckpoint { .. }
                        )
                    }) =>
            {
                (&started.agent_id, Some(started.through))
            }
            Event::AgentInferenceDispatchStarted(_) => return true,
            Event::AgentStandaloneCompactionStarted(started) => {
                (&started.agent_id, started.resume_through)
            }
            _ => return true,
        };
        let Some(through) = through else {
            return true;
        };
        self.runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            .and_then(|cid| self.agent_runtime.agent_registry.agents.get(&cid))
            .is_some_and(|agent| {
                let selected = agent
                    .identity
                    .head
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                agent
                    .identity
                    .agent_id
                    .as_deref()
                    .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                    .is_none_or(|tree| tree.is_ancestor_head(through, selected))
            })
    }

    /// Complete the exact post-commit action carried by an agent publication.
    pub(super) fn complete_agent_publish(
        &mut self,
        cid: &AgentId,
        completion: AgentPublishCompletion,
        through: tau_proto::AgentHead,
    ) {
        self.complete_agent_publish_with_event(cid, completion, through, None);
    }

    /// A committed terminal ends the exact supersession, so later lost
    /// attempts cannot coalesce behind an obsolete prompt.
    fn retire_committed_supersession(&mut self, cid: &AgentId, prompt: &AgentPromptId) {
        let owners = &mut self
            .prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions;
        if owners
            .get(cid)
            .is_some_and(|pending| pending.terminal.agent_prompt_id() == prompt)
        {
            owners.remove(cid);
        }
    }

    /// Use the admitted event for response effects. The folded head can
    /// point at deferred input materialized after the response.
    pub(super) fn complete_agent_publish_with_event(
        &mut self,
        cid: &AgentId,
        completion: AgentPublishCompletion,
        through: tau_proto::AgentHead,
        event: Option<&Event>,
    ) {
        if let AgentPublishCompletion::InlineCompactionDispatch { model, generation } = completion {
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
                && generation == agent.dispatch.inline_compaction_generation
            {
                agent.dispatch.inline_compaction =
                    through
                        .as_option()
                        .map(|node| crate::agent::InlineCompaction {
                            node,
                            model,
                            attempt: None,
                        });
            }
            self.dispatch_prompt_after_publish_idle(cid);
            return;
        }
        if let AgentPublishCompletion::ProviderAttemptFailed {
            agent_prompt_id, ..
        } = completion
        {
            self.retire_committed_supersession(cid, &agent_prompt_id);
            // Failure materializes deferred input even while retry owns
            // dispatch.
            self.resolve_materialized_message_wakes(cid);
            self.complete_provider_attempt_failure(cid, &agent_prompt_id);
            return;
        }
        if let AgentPublishCompletion::UncertainSupersession {
            agent_prompt_id, ..
        } = completion
        {
            self.retire_committed_supersession(cid, &agent_prompt_id);
            return;
        }
        if let AgentPublishCompletion::SubmittedPrompt {
            pivot: _,
            ctx_id,
            response_schema,
            fold_queued_suffix,
        } = completion
        {
            if let Some(ctx_id) = ctx_id
                && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            {
                agent.dispatch.next_prompt = Some(crate::agent::PromptCorrelation {
                    ctx_id,
                    response_schema: response_schema.map(|hint| (through, hint)),
                });
            }
            if fold_queued_suffix {
                self.fold_ordinary_suffix_as_steered(cid);
            }
            return;
        }
        if let AgentPublishCompletion::InitialPromptSubmission { mut correlation } = completion {
            // Existing-main bootstrap can wait behind another turn or be folded
            // into a tool continuation. Only its committed prompt may label
            // the next materialization with this correlation.
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.next_prompt = Some(crate::agent::PromptCorrelation {
                    ctx_id: correlation.ctx_id.clone(),
                    response_schema: correlation
                        .response_schema
                        .take()
                        .map(|hint| (through, hint)),
                });
            }
            correlation.activation_through = Some(through);
            self.prompt_coordination
                .prompt_runtime
                .pending_initial_correlations
                .insert(cid.clone(), correlation);
            return;
        }
        if let AgentPublishCompletion::GatedFinal {
            disposition,
            response_trailers,
            ..
        } = completion
        {
            self.runtime_io
                .provider_terminal_timing
                .start_stage(provider_terminal_timing::ProviderTerminalStage::CommitGatedReducer);
            let off_branch = self.owner_node_is_off_branch(cid, |_| through.as_option());
            if let GatedFinalDisposition::Accept { terminal } = &disposition
                && self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .and_then(|agent| agent.dispatch.pending_cancel.as_ref())
                    .and_then(|pending| pending.agent_prompt_id.as_ref())
                    .is_some_and(|prompt_id| prompt_id != &terminal.response.agent_prompt_id)
            {
                // This earlier terminal remains durable, but a later
                // prompt owns every live completion effect.
                self.runtime_io.provider_terminal_timing.finish_stage(
                    provider_terminal_timing::ProviderTerminalStage::CommitGatedReducer,
                );
                return;
            }
            // Read the actual append: cancellation can strip prepared output,
            // and a challenge still commits its assistant entry. Retire the
            // old window before a reminder can fold queued alert prompts.
            let inline_compaction = !off_branch
                && matches!(event, Some(Event::ProviderResponseFinished(response))
                    if Self::contains_inline_compaction(&response.output_items));
            if inline_compaction {
                self.clear_agent_context_usage(cid);
                self.begin_new_agent_context(cid);
            }
            match disposition {
                GatedFinalDisposition::Challenge { challenge, .. } => {
                    for trailer in response_trailers {
                        trailer.apply(self, cid);
                    }
                    if off_branch {
                        self.finish_abandoned_response(cid);
                    } else {
                        let reminder = self.cli_reply_reminder(
                            cid,
                            through,
                            challenge.replies,
                            challenge.status,
                        );
                        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                            agent.turn.challenge_branch = Some(path_crate_agent::ChallengeBranch {
                                response: through,
                                through,
                            });
                            agent.dispatch.pending_prompts.extend(reminder);
                            if challenge.status {
                                let mut status = PendingPrompt::semantic(
                                    WORKING_FINAL_STATUS_REMINDER.to_owned(),
                                    tau_proto::SemanticEnvelope::StatusReminder,
                                );
                                status.source = PendingPromptSource::FinalChallenge {
                                    owner: through,
                                    replies: None,
                                };
                                agent.dispatch.pending_prompts.push_back(status);
                            }
                        }
                        self.continue_after_gated_final_challenge(cid);
                    }
                }
                GatedFinalDisposition::Accept { mut terminal } => {
                    // Navigation can commit before a parked response. Neither
                    // its own usage nor the selected branch's baseline may
                    // activate the abandoned response's alert policy.
                    if off_branch || inline_compaction {
                        terminal.input_tokens = None;
                        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                            agent.turn.terminal_context_size_alerts.clear();
                        }
                    }
                    // Cancellation can replace a prepared success at the
                    // publication boundary. Only the committed success reports.
                    let successful = matches!(
                        terminal.response.stop_reason,
                        ProviderStopReason::EndTurn
                            | ProviderStopReason::Continue
                            | ProviderStopReason::ToolCalls
                    ) && terminal.response.error.is_none()
                        && terminal.response.failure_kind.is_none();
                    if successful {
                        for trailer in response_trailers {
                            trailer.apply(self, cid);
                        }
                    }
                    if terminal.response.stop_reason != ProviderStopReason::Continue
                        && !matches!(
                            terminal.tool_effect,
                            CommittedOutputLengthToolEffect::Dispatch(_)
                        )
                        && self
                            .agent_runtime
                            .agent_registry
                            .agents
                            .get_mut(cid)
                            .is_some_and(|agent| {
                                let status = &mut agent.turn.work_status;
                                let preserve = successful
                                    && (matches!(
                                        terminal.reducer,
                                        CommittedGatedFinalReducer::Ordinary
                                    ) || status
                                        .has_settled_report_in(agent.turn.outer_turn.active_id()));
                                !preserve && status.invalidate_working()
                            })
                    {
                        self.notify_work_status_transition(cid);
                    }
                    self.complete_committed_gated_final(cid, *terminal, off_branch);
                }
            }
            self.runtime_io
                .provider_terminal_timing
                .finish_stage(provider_terminal_timing::ProviderTerminalStage::CommitGatedReducer);
            return;
        }
        if let AgentPublishCompletion::OutputLengthContinuation { reducer, .. } = completion {
            self.reduce_committed_output_length_continuation(cid, reducer);
            return;
        }
        if let AgentPublishCompletion::OutputLengthSteer { .. } = completion {
            let dormant = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .and_then(tau_core::AgentTree::output_length_dormant_repair)
                .is_some();
            if dormant {
                self.repair_dormant_output_length_lineage(cid);
            } else {
                self.dispatch_activation_after_publish_idle(cid);
            }
            return;
        }
        if let AgentPublishCompletion::OutputLengthPreDeliveryFailure { response, .. } = completion
        {
            if self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| agent.dispatch.pending_cancel.is_some())
            {
                self.prompt_coordination
                    .prompt_runtime
                    .local_route_failures
                    .remove(&response.agent_prompt_id);
                self.finalize_canceled_in_flight_prompt(cid);
                return;
            }
            let completion = Some(AgentPublishCompletion::OutputLengthContinuation {
                cancellation: None,
                batch_parent: self
                    .selected_head_for_agent(cid)
                    .unwrap_or(tau_proto::AgentHead::Root),
                reducer: CommittedOutputLengthContinuation {
                    response: response.clone(),
                    assistant_text: None,
                },
            });
            self.publish_finished_response_for_agent(cid, None, &response, completion, false);
            return;
        }
        if let AgentPublishCompletion::OutputLengthDormantRepair { step, .. } = completion {
            match step {
                DormantOutputLengthCompletion::Owner {
                    activation_cut,
                    steer,
                    ..
                } => {
                    self.retire_dormant_output_length_activation(cid, activation_cut, steer);
                    self.advance_output_length_repair(
                        cid,
                        tau_core::AgentTree::continue_output_length_dormant_repair,
                    );
                }
                DormantOutputLengthCompletion::Steer { .. }
                | DormantOutputLengthCompletion::Terminal { .. } => {
                    self.advance_output_length_repair(
                        cid,
                        tau_core::AgentTree::continue_output_length_dormant_repair,
                    );
                }
                DormantOutputLengthCompletion::Finish { .. } => {
                    if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                        agent.dispatch.pending_cancel = None;
                    }
                    self.set_agent_turn_state(cid, AgentTurnState::Idle);
                    self.emit_info_important(
                        "Output-length continuation failed on its dormant original branch after branch selection changed.",
                    );
                    self.drain_publish_idle_dispatches();
                    self.try_advance_queue();
                }
            }
            return;
        }
        if let AgentPublishCompletion::ReactiveContextRecovery { reducer, .. } = completion {
            self.reduce_committed_reactive_context_recovery(cid, reducer);
            return;
        }
        if let AgentPublishCompletion::ReactiveContextRecoveryStart {
            failure_after_commit,
            ..
        } = completion
        {
            if let Some(mut failure) = failure_after_commit {
                if self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .is_some_and(|agent| agent.dispatch.pending_cancel.is_some())
                {
                    failure.reason = tau_proto::StandaloneCompactionFailureReason::Cancelled;
                }
                self.publish_event_for_agent_with_completion(
                    cid,
                    None,
                    Event::AgentStandaloneCompactionFailed(*failure),
                    Some(AgentPublishCompletion::OwedCompactionFact {
                        batch_parent: through,
                        finished_prompt_to_clear: None,
                    }),
                    false,
                );
            }
            return;
        }
        if let AgentPublishCompletion::StandaloneContextRejection { reducer, .. } = completion {
            self.reduce_committed_standalone_context_rejection(cid, reducer);
            return;
        }
        if let AgentPublishCompletion::OwedCompactionFact {
            finished_prompt_to_clear,
            ..
        } = completion
        {
            if let Some(prompt_id) = finished_prompt_to_clear {
                self.clear_finished_response_prompt_route(&prompt_id);
                self.clear_prompt_tool_snapshot(&prompt_id);
            }
            return;
        }
        if let AgentPublishCompletion::LocalDispatchFailure { .. } = completion {
            return;
        }
        if let AgentPublishCompletion::StandaloneExecutionAccounting { .. } = completion {
            return;
        }
        if let AgentPublishCompletion::RollingCompactionStart = completion {
            return;
        }
        if let AgentPublishCompletion::ToolTerminal { .. }
        | AgentPublishCompletion::ExecFinal { .. } = completion
        {
            return;
        }
        if let AgentPublishCompletion::OrdinarySteer {
            batch_id,
            retry_prompts,
            resume_suffix_on_commit,
            successor,
            ..
        } = completion
        {
            let first = retry_prompts.first().map(|prompt| &prompt.source);
            if let Some(PendingPromptSource::FinalChallenge { owner, replies }) = first
                && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
                && let Some(branch) = agent.turn.challenge_branch.as_mut()
                && branch.response == *owner
            {
                branch.through = through;
                if let Some(addresses) = replies {
                    self.commit_cli_reminder(addresses);
                } else {
                    agent.turn.work_status.record_final_challenge();
                }
            }
            if resume_suffix_on_commit && retry_prompts.len() > 1 {
                self.publish_prompts_as_steered(
                    cid,
                    retry_prompts[1..].to_vec(),
                    Some(AgentPublishCompletion::OrdinarySteer {
                        batch_id,
                        retry_prompts: Vec::new(),
                        successor: successor.clone(),
                        resume_suffix_on_commit: false,
                    }),
                );
                if successor.is_some() {
                    return;
                }
            }
            if retry_prompts.len() <= 1
                && let Some(successor) = successor
            {
                use super::interception::OrdinarySteerSuccessor;
                let result = match successor {
                    OrdinarySteerSuccessor::Coalesced { prompt, order } => {
                        if !self.prompt_pivot_is_current(cid, &prompt) {
                            if resume_suffix_on_commit {
                                self.dispatch_activation_after_publish_idle(cid);
                            }
                            return;
                        }
                        self.dispatch_prompt_for_agent_inner(cid, *prompt, order)
                    }
                    OrdinarySteerSuccessor::Restore(owner) => {
                        use super::dispatch::RestoreProgress;
                        let previous = std::mem::replace(
                            &mut *owner.lock().expect("restore progress"),
                            RestoreProgress::Committed,
                        );
                        let RestoreProgress::Parked(submission) = previous else {
                            return;
                        };
                        self.publish_restore_submission(cid, *submission)
                    }
                };
                if let Err(error) = result {
                    self.emit_harness_failure(&format!(
                        "failed to submit coalesced input: {error}"
                    ));
                }
                return;
            }
            if resume_suffix_on_commit {
                if matches!(first, Some(PendingPromptSource::FinalChallenge { .. })) {
                    self.drain_publish_idle_dispatches();
                } else {
                    self.dispatch_activation_after_publish_idle(cid);
                }
            }
            return;
        }
        let AgentPublishCompletion::StandaloneContinuation {
            transaction_id,
            model,
            activation_cut,
            batch_parent: _,
            source,
            retry_prompts: _,
            complete_on_commit,
            ..
        } = completion
        else {
            unreachable!("gated final returned above")
        };
        if !complete_on_commit {
            return;
        }
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| {
                agent.execution.loop_guard.cycle_state("self-compaction")
                    == Some(LoopCycleState::Blocked)
            })
        {
            self.set_agent_turn_state(cid, AgentTurnState::Idle);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.activation_dispatch =
                    path_crate_agent::ActivationDispatchState::None;
            }
            self.try_advance_queue();
            return;
        }
        let Some((agent_id, agent_prompt_id)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|agent| {
                let durable_agent_id = agent
                    .identity
                    .agent_id
                    .clone()
                    .unwrap_or_else(|| cid.clone());
                (
                    durable_agent_id.clone(),
                    tau_proto::AgentPromptId::parse(format!(
                        "ap-{durable_agent_id}-{}",
                        agent.dispatch.next_prompt_index
                    ))
                    .expect("known-safe AgentPromptId must be valid"),
                )
            })
        else {
            return;
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.next_prompt_index = agent.dispatch.next_prompt_index.saturating_add(1);
            agent.dispatch.activation_dispatch =
                path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
                    retry: None,
                    owner: path_crate_agent::InferenceCheckpointOwner::Standalone {
                        id: transaction_id.clone(),
                    },
                    agent_prompt_id: agent_prompt_id.clone(),
                    through,
                    dispatch: crate::agent::InferenceDispatchOwnership {
                        model: model.clone(),
                        operation: tau_proto::PromptOperation::Inference,
                        activation_cut,
                    },
                };
        }
        // Cold self-terminal repair uses the same continuation as live success,
        // but must leave its checkpoint staged until discovery has authority.
        if !self.session_initialized(&self.session_runtime.current_session_id) {
            return;
        }
        self.prompt_coordination
            .compaction_runtime
            .enqueued_inference_checkpoints
            .insert((agent_id.clone(), transaction_id.clone()));
        self.publish_for_agent_from(
            cid,
            source.as_ref(),
            Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                agent_id,
                transaction_id: Some(transaction_id),
                agent_prompt_id,
                through,
                model,
                operation: tau_proto::PromptOperation::Inference,
                activation_cut,
                output_length_continuation: None,
            }),
        );
    }

    /// Reduce one committed response in an output-length continuation lineage
    /// through the existing common no-tool terminal projection.
    pub(super) fn reduce_committed_output_length_continuation(
        &mut self,
        cid: &AgentId,
        reducer: CommittedOutputLengthContinuation,
    ) {
        self.complete_finished_response_without_tool_calls(
            cid,
            &reducer.response,
            reducer.assistant_text.as_deref(),
        );
    }

    /// Reduce one committed reactive context rejection against current branch
    /// and cancellation authority.
    pub(super) fn reduce_committed_reactive_context_recovery(
        &mut self,
        cid: &AgentId,
        reducer: CommittedReactiveContextRecovery,
    ) {
        let selected = self
            .selected_head_for_agent(cid)
            .unwrap_or(tau_proto::AgentHead::Root);
        let branch_matches = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .is_some_and(|tree| tree.is_ancestor_head(reducer.checkpoint.through, selected));
        let cancelled = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.dispatch.pending_cancel.is_some());
        if !branch_matches || cancelled {
            self.terminalize_replay_blocked_context_recovery(
                cid,
                &reducer.checkpoint,
                if cancelled {
                    tau_proto::StandaloneCompactionFailureReason::Cancelled
                } else {
                    tau_proto::StandaloneCompactionFailureReason::StaleBranch
                },
            );
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.pending_cancel = None;
            }
            return;
        }
        self.start_reactive_compaction_for_checkpoint(
            cid,
            &reducer.checkpoint,
            reducer.source.as_ref(),
        );
    }

    /// Retain a rejected completion-bearing envelope without synthesizing an
    /// activation token or draining its prompt payload.
    pub(super) fn retain_rejected_agent_publish(
        &mut self,
        sync: Option<&ConversationHeadSync>,
        event: &Event,
        semantic_parent: tau_core::AgentEventParent,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        if self.retain_rejected_tool_terminal(sync, event, semantic_parent, source) {
            return;
        }
        let Some((cid, mut completion)) = sync.and_then(|sync| {
            sync.completion()
                .cloned()
                .map(|completion| (sync.cid.clone(), completion))
        }) else {
            return;
        };
        if matches!(completion, AgentPublishCompletion::SubmittedPrompt { .. }) {
            // The input was not admitted. Its correlation is transient and
            // following inputs still belong to the pending queue.
            return;
        }
        if matches!(
            completion,
            AgentPublishCompletion::InlineCompactionDispatch { .. }
        ) {
            // Inline compatibility has no durable request or retained retry.
            // The ordinary publication failure notice remains its diagnostic.
            return;
        }
        if let AgentPublishCompletion::InitialPromptSubmission { correlation } = completion {
            self.runtime_io
                .publication
                .idle_dispatches
                .retain(|dispatch| dispatch.cid != cid);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.dispatch.in_flight_prompt = None;
            }
            self.set_agent_turn_state(&cid, AgentTurnState::Idle);
            self.publish_initial_prompt_failed(
                correlation,
                tau_proto::AgentPromptFailureStage::Submission,
                "failed to commit initial prompt",
            );
            return;
        }
        let owning_branch = completion
            .owned_publication_branch()
            .expect("non-retained completions return before ownership capture");
        let publication = OwnedPublication {
            approved_event: Box::new(event.clone()),
            semantic_parent,
            owning_branch,
            retry_policy: OwnedPublicationRetryPolicy::ApprovedEventWithoutInterception,
        };
        if matches!(
            completion,
            AgentPublishCompletion::UncertainSupersession { .. }
        ) && let Some(owner) = self
            .prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .get_mut(&cid)
        {
            owner.phase = UncertainSupersessionPhase::RetainedRetry;
        }
        if let AgentPublishCompletion::StandaloneExecutionAccounting { key } = completion {
            self.prompt_coordination
                .standalone_accounting
                .retained
                .insert(
                    key,
                    RetainedStandaloneAccountingPublication {
                        cid,
                        publication,
                        source: source.cloned(),
                    },
                );
            return;
        }
        if let AgentPublishCompletion::StandaloneContinuation { transaction_id, .. } = &completion {
            self.discard_deferred_standalone_continuation_batch(&cid, transaction_id);
        }
        if let AgentPublishCompletion::OrdinarySteer {
            batch_id,
            resume_suffix_on_commit,
            ..
        } = &mut completion
        {
            *resume_suffix_on_commit = true;
            self.discard_deferred_ordinary_steer_batch(&cid, *batch_id);
        }
        self.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .insert(
                cid,
                RetainedAgentPublish {
                    completion,
                    publication: Some(publication),
                },
            );
    }

    /// Releases runtime de-duplication after semantic persistence rejects an
    /// eager start. The durable decision remains authoritative for a later
    /// distinct progress-triggered retry.
    pub(super) fn clear_rejected_eager_compaction_start(&mut self, event: &Event) {
        let (agent_id, decision_id) = match event {
            Event::AgentStandaloneCompactionStarted(started) => {
                let decision_id = match &started.trigger {
                    tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { decision_id } => {
                        decision_id
                    }
                    tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure {
                        decision_id: Some(decision_id),
                        ..
                    } => decision_id,
                    _ => return,
                };
                (&started.agent_id, decision_id)
            }
            Event::AgentStandaloneCompactionFailed(failed)
                if failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch =>
            {
                (&failed.agent_id, &failed.transaction_id)
            }
            _ => return,
        };
        if let Some(cid) = self.runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            && agent
                .turn
                .automatic_compaction
                .start_is_pending_for(decision_id)
        {
            agent.turn.automatic_compaction.clear_start(decision_id);
        }
    }

    /// Progress invalidates an unsent pivot, even if the same cycle recurs.
    fn prompt_pivot_is_current(&self, cid: &AgentId, prompt: &PendingPrompt) -> bool {
        prompt.pivot().is_none_or(|pivot| {
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| agent.execution.loop_guard.owns_pivot(pivot))
        })
    }

    /// Republish one retained completion envelope only on its owning branch.
    pub(super) fn retry_pending_agent_publish_completion(&mut self, cid: &AgentId) {
        self.retry_tool_outputs(cid);
        self.retry_placeholders(cid);
        self.retry_retained_tool_terminals(cid);
        let Some(mut retained) = self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .remove(cid)
        else {
            return;
        };
        // A cold continuation has not passed interception yet, so it has no
        // OwnedPublication. Its successful boundary still owns the entire
        // batch.
        if let AgentPublishCompletion::StandaloneContinuation { batch_parent, .. } =
            &retained.completion
            && !self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .is_some_and(|tree| {
                    tree.is_ancestor_head(
                        *batch_parent,
                        self.selected_head_for_agent(cid)
                            .unwrap_or(tau_proto::AgentHead::Root),
                    )
                })
        {
            self.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .insert(cid.clone(), retained);
            return;
        }
        if let AgentPublishCompletion::UncertainSupersession {
            agent_prompt_id, ..
        } = &retained.completion
            && !self.uncertain_supersession_is_eligible(cid, agent_prompt_id)
        {
            self.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .insert(cid.clone(), retained);
            return;
        }
        if let AgentPublishCompletion::ReactiveContextRecoveryStart { checkpoint, .. } =
            &retained.completion
        {
            let selected = self
                .selected_head_for_agent(cid)
                .unwrap_or(tau_proto::AgentHead::Root);
            let branch_matches = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .is_some_and(|tree| tree.is_ancestor_head(checkpoint.through, selected));
            let cancelled = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| agent.dispatch.pending_cancel.is_some());
            if !branch_matches || cancelled {
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                    agent.dispatch.activation_dispatch =
                        path_crate_agent::ActivationDispatchState::ContextRecoveryPending {
                            checkpoint: checkpoint.clone(),
                        };
                }
                self.terminalize_replay_blocked_context_recovery(
                    cid,
                    checkpoint,
                    if cancelled {
                        tau_proto::StandaloneCompactionFailureReason::Cancelled
                    } else {
                        tau_proto::StandaloneCompactionFailureReason::StaleBranch
                    },
                );
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                    agent.dispatch.pending_cancel = None;
                }
                return;
            }
        }
        if let Some(publication) = retained.publication.as_ref() {
            let selected = self
                .selected_head_for_agent(cid)
                .unwrap_or(tau_proto::AgentHead::Root);
            let branch_matches = match publication.owning_branch {
                OwnedPublicationBranch::SemanticParent
                | OwnedPublicationBranch::SelectedAtAdmission => true,
                OwnedPublicationBranch::Exact(owner) => selected == owner,
                OwnedPublicationBranch::DescendantOf(owner) => self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .and_then(|agent| agent.identity.agent_id.as_deref())
                    .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                    .is_some_and(|tree| tree.is_ancestor_head(owner, selected)),
            };
            if !branch_matches {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .insert(cid.clone(), retained);
                return;
            }
        }

        // An approved event is immutable. Progress or a head move can
        // invalidate only the pivots that have not entered publication yet.
        let approved = retained.publication.is_some();
        if let AgentPublishCompletion::OrdinarySteer { retry_prompts, .. }
        | AgentPublishCompletion::StandaloneContinuation { retry_prompts, .. } =
            &mut retained.completion
        {
            let mut keep_approved = approved;
            retry_prompts.retain(|prompt| {
                std::mem::take(&mut keep_approved) || self.prompt_pivot_is_current(cid, prompt)
            });
            if retry_prompts.is_empty() && !approved {
                if let AgentPublishCompletion::StandaloneContinuation {
                    complete_on_commit, ..
                } = &mut retained.completion
                {
                    *complete_on_commit = true;
                }
                let through = self
                    .selected_head_for_agent(cid)
                    .unwrap_or(tau_proto::AgentHead::Root);
                self.complete_agent_publish(cid, retained.completion, through);
                return;
            }
        }
        let retry_prompts = match &retained.completion {
            AgentPublishCompletion::OrdinarySteer { retry_prompts, .. }
            | AgentPublishCompletion::StandaloneContinuation { retry_prompts, .. } => {
                Some(retry_prompts.clone())
            }
            _ => None,
        };
        let RetainedAgentPublish {
            mut completion,
            publication,
        } = retained;
        if let Some(publication) = publication {
            let continuation_after_retry = match &completion {
                AgentPublishCompletion::StandaloneContinuation { .. } => Some(completion.clone()),
                _ => None,
            };
            match publication.retry_policy {
                OwnedPublicationRetryPolicy::ApprovedEventWithoutInterception => {}
            }
            if let AgentPublishCompletion::StandaloneContinuation {
                complete_on_commit, ..
            } = &mut completion
            {
                *complete_on_commit = retry_prompts
                    .as_ref()
                    .is_some_and(|prompts| prompts.len() == 1);
            }
            let parent = if matches!(
                publication.owning_branch,
                OwnedPublicationBranch::SelectedAtAdmission
            ) {
                tau_core::AgentEventParent::from_head(
                    self.selected_head_for_agent(cid)
                        .unwrap_or(tau_proto::AgentHead::Root),
                )
            } else {
                publication.semantic_parent
            };
            self.commit_approved_agent_retry(
                cid,
                *publication.approved_event,
                completion,
                parent,
                None,
            );
            if continuation_after_retry.is_none() {
                return;
            }
            if self
                .prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(cid)
                || retry_prompts
                    .as_ref()
                    .is_none_or(|prompts| prompts.len() <= 1)
            {
                return;
            }
            let retry_prompts =
                retry_prompts.expect("only standalone continuation can retain a prompt suffix");
            let remaining = continuation_after_retry
                .expect("only standalone continuations retain a prompt suffix");
            self.publish_prompts_as_steered(cid, retry_prompts[1..].to_vec(), Some(remaining));
            return;
        }

        let Some(retry_prompts) = retry_prompts.filter(|prompts| !prompts.is_empty()) else {
            return;
        };
        self.publish_prompts_as_steered(cid, retry_prompts, Some(completion));
    }

    /// Retry retained append-rejected publications when ordinary runtime input
    /// proves that the harness is making progress again.
    pub(super) fn retry_pending_agent_publications(&mut self) {
        self.retry_retained_start_terminals();
        self.retry_retained_ui_boundary_facts();
        self.retry_retained_agent_publications();
        self.retry_pending_outer_turn_finishes();
        if !self
            .runtime_io
            .publication
            .capacity_rejected_activations
            .is_empty()
        {
            self.retry_capacity_rejected_activations();
        }
    }

    fn retry_pending_outer_turn_finishes(&mut self) {
        let pending_finishes = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .filter(|(_, agent)| {
                matches!(
                    agent.turn.outer_turn,
                    path_crate_agent::OuterTurnRuntimeState::FinishRetry(_)
                )
            })
            .map(|(cid, _)| cid.clone())
            .collect::<Vec<_>>();
        for cid in pending_finishes {
            self.retry_outer_turn_finish(&cid);
        }
    }
    /// Retry exact append-rejected manual compaction starts without deriving a
    /// replacement transaction or dispatching provider work twice.
    fn retry_retained_ui_boundary_facts(&mut self) {
        let rejected_ui_boundary_facts = std::mem::take(
            &mut self
                .prompt_coordination
                .compaction_runtime
                .rejected_ui_boundary_facts,
        );
        for (cid, event) in rejected_ui_boundary_facts {
            self.publish_for_agent(&cid, event);
        }
    }

    /// Retry exact append-rejected accounting facts independently from
    /// outcomes.
    pub(super) fn retry_pending_standalone_accounting_publications(&mut self) {
        let mut keys = self
            .prompt_coordination
            .standalone_accounting
            .retained
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        keys.sort_by(|left, right| {
            left.0
                .as_str()
                .cmp(right.0.as_str())
                .then_with(|| left.1.get().cmp(&right.1.get()))
                .then_with(|| left.2.cmp(&right.2))
        });
        for key in keys {
            let Some(retained) = self
                .prompt_coordination
                .standalone_accounting
                .retained
                .remove(&key)
            else {
                continue;
            };
            let completion = AgentPublishCompletion::StandaloneExecutionAccounting { key };
            self.commit_approved_agent_retry(
                &retained.cid,
                *retained.publication.approved_event,
                completion,
                retained.publication.semantic_parent,
                retained.source.as_ref(),
            );
        }
    }

    /// Advance one core-projected dormant output-length repair step, restoring
    /// the selected sibling before deriving the next step.
    pub(super) fn repair_dormant_output_length_lineage(&mut self, cid: &AgentId) {
        self.advance_output_length_repair(cid, tau_core::AgentTree::output_length_dormant_repair);
    }

    fn advance_output_length_repair(
        &mut self,
        cid: &AgentId,
        project: fn(&tau_core::AgentTree) -> Option<tau_core::OutputLengthDormantRepair>,
    ) {
        let Some((agent_id, repair)) =
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| {
                    let agent_id = agent.identity.agent_id.clone()?;
                    let repair =
                        project(self.session_runtime.agent_store.agent(agent_id.as_str())?)?;
                    Some((agent_id, repair))
                })
        else {
            return;
        };
        let runtime = &mut self.prompt_coordination.prompt_runtime;
        match runtime
            .pending_publish_completions
            .get(cid)
            .map(|entry| &entry.completion)
        {
            None
            | Some(
                AgentPublishCompletion::OutputLengthSteer { .. }
                | AgentPublishCompletion::OutputLengthContinuation { .. },
            ) => {}
            // Terminal proves the successor has no durable prompt start. Its
            // synthetic start can no longer retry on the selected branch.
            Some(AgentPublishCompletion::OutputLengthPreDeliveryFailure { response, .. })
                if matches!(&repair, tau_core::OutputLengthDormantRepair::Terminal { owner, .. }
                    if owner.agent_prompt_id == response.agent_prompt_id) =>
            {
                runtime
                    .local_route_failures
                    .remove(&response.agent_prompt_id);
            }
            Some(_) => return,
        }
        runtime.pending_publish_completions.remove(cid);
        let (event, step) = match repair {
            tau_core::OutputLengthDormantRepair::Steer { parent, .. } => {
                let prompt = PendingPrompt::output_length_continuation();
                let internal_kind = prompt.internal_kind();
                (
                    Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                        internal_content: None,
                        delayed: false,
                        agent_id: agent_id.clone(),
                        inference_activation: true,
                        submission_source: prompt.submission_source,
                        text: prompt.text,
                        trusted_internal_spans: prompt.trusted_internal_spans,
                        message_class: prompt.message_class,
                        self_compaction_terminal: None,
                        internal_kind,
                        ctx_id: None,
                    }),
                    DormantOutputLengthCompletion::Steer {
                        fold_parent: tau_core::AgentEventParent::from_head(parent),
                    },
                )
            }
            tau_core::OutputLengthDormantRepair::Owner {
                source,
                successor_agent_prompt_id,
                outer_turn_id,
                through,
                plan_parent: _,
            } => {
                let activation_cut = source.activation_cut;
                (
                    Event::AgentInferenceDispatchStarted(
                        tau_proto::AgentInferenceDispatchStarted {
                            agent_id: agent_id.clone(),
                            transaction_id: None,
                            agent_prompt_id: successor_agent_prompt_id,
                            through,
                            model: source.model,
                            operation: source.operation,
                            activation_cut,
                            output_length_continuation: Some(
                                tau_proto::OutputLengthContinuationOwner {
                                    source_agent_prompt_id: source.agent_prompt_id,
                                    outer_turn_id,
                                    ordinal: 1,
                                },
                            ),
                        },
                    ),
                    DormantOutputLengthCompletion::Owner {
                        fold_parent: tau_core::AgentEventParent::from_head(through),
                        activation_cut,
                        steer: through,
                    },
                )
            }
            tau_core::OutputLengthDormantRepair::Terminal { owner, parent } => {
                // The synthetic terminal now owns this pre-start checkpoint,
                // even if persistence rejects the first append.
                let parked = &mut self
                    .prompt_coordination
                    .context_discovery
                    .parked_materializations;
                if parked
                    .get(&agent_id)
                    .is_some_and(|p| p.cid == *cid && p.prompt_id == owner.agent_prompt_id)
                {
                    parked.remove(&agent_id);
                }
                if self.parked_recall_prompt_id(cid) == Some(&owner.agent_prompt_id) {
                    self.cancel_prompt_recall(cid);
                }
                self.release_provider_attempt_for_agent(cid);
                let continuation = owner
                    .output_length_continuation
                    .expect("dormant terminal owner carries continuation");
                (
                    Event::ProviderResponseFinished(ProviderResponseFinished {
                        dispatch_to_first_semantic_us: None,
                        compaction_input_bytes: None,
                        error_category: None,
                        automatic_compaction_decision: None,
                        agent_prompt_id: owner.agent_prompt_id,
                        agent_id: agent_id.clone(),
                        output_items: Vec::new(),
                        stop_reason: ProviderStopReason::Error,
                        error: Some("output-length continuation branch was deselected".to_owned()),
                        failure_kind: Some(tau_proto::ProviderFailureKind::Unknown),
                        context_limit_telemetry: None,
                        interrupted_retry: false,
                        accepted_trailer_text: Vec::new(),
                        full_tool_call_displays: Vec::new(),
                        streamed_tool_items: Vec::new(),
                        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
                        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
                        output_length_disposition:
                            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                                outer_turn_id: continuation.outer_turn_id,
                                source_agent_prompt_id: continuation.source_agent_prompt_id,
                                ordinal: continuation.ordinal,
                                outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                                outer_turn_finish_owed: true,
                            },
                        provider_attempt: Default::default(),
                        originator: PromptOriginator::User,
                        usage: None,
                        estimated_api_cost_rates: None,
                        estimated_api_cost_increment: None,
                        compaction_original_input_tokens: None,
                        compaction_output_tokens: None,
                        backend: None,
                        provider_response_id: None,
                        ws_pool_delta: None,
                    }),
                    DormantOutputLengthCompletion::Terminal {
                        fold_parent: tau_core::AgentEventParent::from_head(parent),
                    },
                )
            }
            tau_core::OutputLengthDormantRepair::Finish {
                outer_turn_id,
                parent,
            } => {
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                    agent.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::FinishInFlight(
                        outer_turn_id.clone(),
                    );
                }
                (
                    Event::AgentOuterTurnFinished(tau_proto::AgentOuterTurnFinished {
                        automatic_compaction_decision: None,
                        agent_id: agent_id.clone(),
                        session_id: self.session_runtime.current_session_id.clone(),
                        outer_turn_id,
                        disposition: tau_proto::AgentOuterTurnDisposition::Settled,
                    }),
                    DormantOutputLengthCompletion::Finish {
                        fold_parent: tau_core::AgentEventParent::from_head(parent),
                    },
                )
            }
        };
        let parent = step.fold_parent();
        self.enqueue_publish(
            None,
            event,
            true,
            true,
            Some(ConversationHeadSync {
                tool_runtime_reminder: None,
                user_response_baseline: None,
                cid: cid.clone(),
                agent_id: Some(agent_id),
                session_generation: self.session_runtime.current_session_generation,
                fold_parent: Some(parent),
                suppress_activation_dispatch: true,
                continuation: Some(PostCommitContinuation::AgentPublish(Box::new(
                    AgentPublishCompletion::OutputLengthDormantRepair { step },
                ))),
                notify_watchers: false,
            }),
        );
    }

    /// Re-publishes one append-rejected finish while keeping one in-flight
    /// owner.
    pub(super) fn retry_outer_turn_finish(&mut self, cid: &AgentId) {
        let Some(finish) = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .and_then(|agent| {
                let path_crate_agent::OuterTurnRuntimeState::FinishRetry(outer_turn_id) =
                    &agent.turn.outer_turn
                else {
                    return None;
                };
                let outer_turn_id = outer_turn_id.clone();
                agent.turn.outer_turn =
                    path_crate_agent::OuterTurnRuntimeState::FinishInFlight(outer_turn_id.clone());
                Some(tau_proto::AgentOuterTurnFinished {
                    automatic_compaction_decision: agent
                        .turn
                        .automatic_compaction
                        .decision_id()
                        .cloned(),
                    agent_id: agent.identity.agent_id.clone()?,
                    session_id: agent.identity.session_id.clone(),
                    outer_turn_id,
                    disposition: tau_proto::AgentOuterTurnDisposition::Settled,
                })
            })
        else {
            return;
        };
        self.publish_for_agent(cid, Event::AgentOuterTurnFinished(finish));
    }

    /// Retains one exact finish only after its durable append is rejected.
    pub(super) fn retain_rejected_outer_turn_finish(&mut self, event: &Event) {
        let Event::AgentOuterTurnFinished(finished) = event else {
            return;
        };
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(finished.agent_id.as_str()))
        else {
            return;
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            && matches!(
                &agent.turn.outer_turn,
                path_crate_agent::OuterTurnRuntimeState::FinishInFlight(id)
                    if id == &finished.outer_turn_id
            )
        {
            agent.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::FinishRetry(
                finished.outer_turn_id.clone(),
            );
        }
    }

    /// Retry retained standalone checkpoints on external capacity/progress
    /// wakes, never from their own rejection. Only previously attempted owners
    /// qualify; an unresolved cold owner still waits for discovery authority.
    fn retry_pending_standalone_inference_checkpoints(&mut self) {
        if !self.session_initialized(&self.session_runtime.current_session_id) {
            return;
        }
        let retained = &mut self
            .prompt_coordination
            .compaction_runtime
            .capacity_rejected_inference_checkpoints;
        let registry = &self.agent_runtime.agent_registry;
        retained.retain(|(agent_id, transaction_id)| {
            registry
                .agent_routes
                .get(agent_id)
                .and_then(|cid| registry.agents.get(cid))
                .is_some_and(|agent| {
                    agent.identity.agent_id.as_ref() == Some(agent_id)
                        && matches!(
                            &agent.dispatch.activation_dispatch,
                            path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
                                owner: path_crate_agent::InferenceCheckpointOwner::Standalone { id },
                                ..
                            } if id == transaction_id
                        )
                })
        });
        let pending = self
            .prompt_coordination
            .compaction_runtime
            .capacity_rejected_inference_checkpoints
            .iter()
            .filter_map(|(agent_id, _)| {
                self.runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            })
            .collect::<Vec<_>>();
        for cid in pending {
            self.retry_standalone_inference_checkpoint(&cid);
        }
    }

    /// Retry the exact standalone-owned inference checkpoint after capacity
    /// recovery, runtime progress, or branch reselection, retaining
    /// `AwaitingCheckpoint` until a commit succeeds.
    pub(super) fn retry_standalone_inference_checkpoint(&mut self, cid: &AgentId) {
        if self.agent_shutdown_requested() {
            return;
        }
        let Some((agent_id, transaction_id, agent_prompt_id, through, dispatch)) =
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| {
                    let path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
                        owner:
                            path_crate_agent::InferenceCheckpointOwner::Standalone {
                                id: transaction_id,
                            },
                        agent_prompt_id,
                        through,
                        dispatch,
                        ..
                    } = &agent.dispatch.activation_dispatch
                    else {
                        return None;
                    };
                    Some((
                        agent.identity.agent_id.clone()?,
                        transaction_id.clone(),
                        agent_prompt_id.clone(),
                        *through,
                        dispatch.clone(),
                    ))
                })
        else {
            return;
        };
        let key = (agent_id.clone(), transaction_id.clone());
        if self
            .prompt_coordination
            .compaction_runtime
            .enqueued_inference_checkpoints
            .contains(&key)
        {
            return;
        }
        let event =
            Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                agent_id,
                transaction_id: Some(transaction_id),
                agent_prompt_id,
                through,
                model: dispatch.model,
                operation: dispatch.operation,
                activation_cut: dispatch.activation_cut,
                output_length_continuation: None,
            });
        if !self.activation_successor_matches_selected_head(&event) {
            return;
        }
        self.prompt_coordination
            .compaction_runtime
            .enqueued_inference_checkpoints
            .insert(key);
        self.publish_for_agent(cid, event);
    }

    /// Roll back an ordinary successor that did not commit while retaining its
    /// branch-owned obligation.
    ///
    /// A standalone successor instead retains `AwaitingCheckpoint`: its durable
    /// compaction transaction is the sole continuation owner and is retried on
    /// eligible branch reselection.
    pub(super) fn rollback_rejected_activation_successor(&mut self, event: &Event) {
        let Event::AgentInferenceDispatchStarted(started) = event else {
            return;
        };
        self.prompt_coordination
            .prompt_runtime
            .pending_materialization_timings
            .remove(&started.agent_prompt_id);
        if let Some(transaction_id) = &started.transaction_id {
            self.prompt_coordination
                .compaction_runtime
                .enqueued_inference_checkpoints
                .remove(&(started.agent_id.clone(), transaction_id.clone()));
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(started.agent_id.as_str()))
        else {
            return;
        };
        let ordinary_reservation = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .is_some_and(|agent| {
                matches!(
                    &agent.dispatch.activation_dispatch,
                    crate::agent::ActivationDispatchState::AwaitingCheckpoint {
                        owner: crate::agent::InferenceCheckpointOwner::Inference,
                        agent_prompt_id,
                        through,
                        ..
                    } if agent_prompt_id == &started.agent_prompt_id && through == &started.through
                )
            });
        if !ordinary_reservation {
            // A standalone-owned checkpoint is the sole continuation owner for
            // its durable transaction. Keep AwaitingCheckpoint intact when its
            // successor does not commit; unlike an ordinary activation, it has
            // no deferred branch obligation from which to reconstruct
            // ownership.
            return;
        }
        let mut retained_output_length = false;
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
            agent.dispatch.activation_dispatch = path_crate_agent::ActivationDispatchState::None;
            if matches!(
                &agent.turn.output_length_continuation,
                path_crate_agent::OutputLengthContinuationState::OwnerPending(continuation)
                    if continuation.plan.agent_prompt_id == started.agent_prompt_id
            ) {
                let path_crate_agent::OutputLengthContinuationState::OwnerPending(continuation) =
                    std::mem::take(&mut agent.turn.output_length_continuation)
                else {
                    unreachable!("matched owner-pending continuation");
                };
                agent.turn.output_length_continuation =
                    path_crate_agent::OutputLengthContinuationState::OwnerReady(continuation);
                agent.dispatch.pending_replay_activation = true;
                agent.turn.turn_state = AgentTurnState::Idle;
                retained_output_length = true;
            }
        }
        if retained_output_length {
            self.emit_harness_failure(
                "output-length continuation owner did not commit; retaining the durable obligation",
            );
            return;
        }
        self.discard_finished_response_prompt_tracking(&started.agent_prompt_id);
        if self.has_pending_response_continuation(&cid) {
            // Rejected checkpoint admission has not consumed its durable
            // source. Keep the outer turn and queued branch obligation alive.
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.turn.turn_state = AgentTurnState::Idle;
            }
            return;
        }
        self.set_agent_turn_state(&cid, AgentTurnState::Idle);
    }

    /// Retains one durable activation after its synchronized
    /// inference checkpoint was rejected before canonical admission.
    pub(super) fn retain_admission_rejected_activation_successor(&mut self, event: &Event) {
        let Event::AgentInferenceDispatchStarted(started) = event else {
            return;
        };
        if let Some(transaction_id) = &started.transaction_id {
            self.prompt_coordination
                .compaction_runtime
                .capacity_rejected_inference_checkpoints
                .insert((started.agent_id.clone(), transaction_id.clone()));
            return;
        }
        if started.output_length_continuation.is_some() {
            return;
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(started.agent_id.as_str()))
        else {
            return;
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
            agent.dispatch.pending_replay_activation = true;
            self.runtime_io
                .publication
                .capacity_rejected_activations
                .insert(cid, started.clone());
        }
    }

    pub(super) fn pending_external_receive_message_id(
        event: &Event,
    ) -> Option<&tau_proto::AgentMessageId> {
        let Event::AgentMessageReceived(message) = event else {
            return None;
        };
        Some(&message.message_id)
    }

    pub(super) fn validate_pending_external_receive_before_commit(
        &mut self,
        event: &Event,
    ) -> bool {
        let Some(message_id) = Self::pending_external_receive_message_id(event) else {
            return true;
        };
        // Interception can outlive the pinned native offer. Revalidate
        // before committing any draft content to main.
        let native = match self
            .peer_messaging
            .pending_external_receive_acks
            .get(message_id)
            .map(|p| &p.completion)
        {
            Some(PendingPeerReceiveCompletion::Draft(n)) => {
                n.native.clone().map(|pin| (pin, n.caller.clone()))
            }
            _ => None,
        };
        let draft_live = native.is_none_or(|((source, handle), actor)| {
            self.native_draft_is_current(&source, handle, &actor)
        });
        let Some(pending) = self
            .peer_messaging
            .pending_external_receive_acks
            .get(message_id)
        else {
            return matches!(event, Event::AgentMessageReceived(m) if m.route_request.is_none());
        };
        let completion_live = match &pending.completion {
            PendingPeerReceiveCompletion::Draft(n) => {
                self.live_message_call_owner(&n.call.0) == Some(&n.caller)
                    && (n.native.is_some()
                        || (self.live_consent_owner(&n.parties[0].0.agent).is_some()
                            && n.parties
                                .iter()
                                .all(|p| self.exposes_peer_message(&p.0.agent))))
                    && n.parties
                        .iter()
                        .all(|p| self.peer_member(&p.0.agent).as_ref() == Some(p))
            }
            PendingPeerReceiveCompletion::RouteWorker(n) => n.is_current(self),
            PendingPeerReceiveCompletion::ReviewNotice { source, call_id } => {
                self.review_continuation_is_live(source)
                    && self.review_tool_matches(source, call_id)
                    && self.review_notice_matches(source, &pending.expected_receive.message_id)
            }
            PendingPeerReceiveCompletion::Release {
                conversation_id,
                call_id,
                ..
            } => {
                self.tool_routing.tool_runtime.tool_agents.get(call_id) == Some(conversation_id)
                    && self.peer_release_is_valid(conversation_id, &pending.expected_receive)
            }
            PendingPeerReceiveCompletion::Cli { client_id } => {
                self.peer_messaging.cli_connections.get(client_id)
                    == Some(&self.session_runtime.current_session_generation)
            }
            PendingPeerReceiveCompletion::Remote { client_id, pin, .. } => {
                self.peer_messaging
                    .external_message_peers
                    .contains(client_id)
                    && pin.as_deref().is_none_or(|p| match p {
                        super::Submission::Direct(p) => self.direct_still_live(p),
                        super::Submission::Connected(p) => self.accepts_peer_pin(
                            p,
                            &p.origin.local.owner.session,
                            &pending.expected_receive.sender_id,
                            &self.session_runtime.current_session_id,
                            // The concrete landing is validated separately
                            // below. Recheck the address authenticated before
                            // selection.
                            pending
                                .expected_receive
                                .peer_address
                                .as_ref()
                                .unwrap_or(&pending.recipient),
                        ),
                    })
            }
            PendingPeerReceiveCompletion::Local {
                conversation_id,
                call_id,
                outbound_pin,
                ..
            } => {
                self.agent_runtime
                    .agent_registry
                    .agents
                    .contains_key(conversation_id)
                    && outbound_pin.as_deref().is_none_or(|pin| {
                        self.live_message_call_owner(call_id) == Some(conversation_id)
                            && self
                                .peer_sender(
                                    conversation_id,
                                    &pin.destination.local.owner.session,
                                    &tau_proto::ExternalAgentMessageRecipient::Exact(
                                        pin.selected.target.agent.clone(),
                                    ),
                                )
                                .and_then(|s| {
                                    s.pin(
                                        pin.destination.clone(),
                                        pin.selected.clone(),
                                        &tau_proto::ExternalAgentMessageRecipient::Exact(
                                            pin.selected.target.agent.clone(),
                                        ),
                                    )
                                })
                                .as_ref()
                                == Some(pin)
                    })
            }
        };
        let recipient_id = &pending.expected_receive.recipient_id;
        let route_valid = match &pending.recipient {
            tau_proto::ExternalAgentMessageRecipient::Exact(agent_id) => {
                match &pending.expected_receive.peer_review {
                    Some(tau_proto::PeerMessageReview::Pending { intended_recipient }) => {
                        matches!(
                            pending.completion,
                            PendingPeerReceiveCompletion::Remote { .. }
                        ) && agent_id == intended_recipient
                            && self.agent_message_recipient_status(agent_id.as_str())
                                == AgentMessageRecipientStatus::Live
                            && self.peer_entrypoint_recipient_is_eligible(recipient_id)
                    }
                    None => {
                        agent_id == recipient_id
                            && (self.main_agent_id() != Some(agent_id)
                                || self.main_agent_is_eligible(agent_id))
                    }
                    Some(tau_proto::PeerMessageReview::Released { .. }) => {
                        matches!(
                            pending.completion,
                            PendingPeerReceiveCompletion::Release { .. }
                        ) && agent_id == recipient_id
                    }
                    Some(tau_proto::PeerMessageReview::Notice { source, .. }) => {
                        matches!(&pending.completion, PendingPeerReceiveCompletion::ReviewNotice { source: expected, .. } if expected == source)
                            && agent_id == recipient_id
                    }
                    Some(tau_proto::PeerMessageReview::Outbound { .. }) => false,
                }
            }
            tau_proto::ExternalAgentMessageRecipient::BareEntrypoint => {
                self.peer_entrypoint_recipient_is_eligible(recipient_id)
            }
        };
        let valid = pending.session_generation == self.session_runtime.current_session_generation
            && !pending.canceled
            && draft_live
            && completion_live
            && route_valid
            && matches!(
                event,
                Event::AgentMessageReceived(message)
                    if message == &pending.expected_receive
                        && self.agent_message_recipient_status(message.recipient_id.as_str())
                            == AgentMessageRecipientStatus::Live
            );
        if !valid {
            let fallback_failure =
                if pending.session_generation != self.session_runtime.current_session_generation {
                    tau_proto::ExternalAgentMessageFailure::TargetSessionChanged
                } else if matches!(
                    pending.recipient,
                    tau_proto::ExternalAgentMessageRecipient::BareEntrypoint
                ) {
                    if !self.has_peer_entrypoint() {
                        tau_proto::ExternalAgentMessageFailure::NoInterSessionReceiver
                    } else {
                        tau_proto::ExternalAgentMessageFailure::Rejected
                    }
                } else {
                    match self.agent_message_recipient_status(recipient_id.as_str()) {
                        AgentMessageRecipientStatus::Stopped => {
                            tau_proto::ExternalAgentMessageFailure::RecipientStopped
                        }
                        AgentMessageRecipientStatus::RestoredUnavailable => {
                            tau_proto::ExternalAgentMessageFailure::RecipientRestoredUnavailable
                        }
                        AgentMessageRecipientStatus::Unknown => {
                            tau_proto::ExternalAgentMessageFailure::RecipientUnknown
                        }
                        AgentMessageRecipientStatus::Live => {
                            tau_proto::ExternalAgentMessageFailure::Rejected
                        }
                    }
                };
            self.fail_pending_external_receive(
                event,
                "peer target changed before receive commit",
                fallback_failure,
            );
        }
        valid
    }

    pub(super) fn fail_pending_external_receive(
        &mut self,
        event: &Event,
        error: &str,
        failure: tau_proto::ExternalAgentMessageFailure,
    ) {
        if let Event::PeerMessageReviewUpdated(update) = event {
            if self.review_update_matches(update) {
                self.fail_peer_review(&update.source, error);
            }
            return;
        }
        let Some(message_id) = Self::pending_external_receive_message_id(event) else {
            return;
        };
        let Some(pending) = self
            .peer_messaging
            .pending_external_receive_acks
            .remove(message_id)
        else {
            return;
        };
        // Disconnect already released canceled admissions before draining
        // publishes.
        if pending.canceled {
            return;
        }
        self.release_peer_input_rate(
            &pending.expected_receive.recipient_id,
            pending.rate_admitted_at,
        );
        if pending.session_generation != self.session_runtime.current_session_generation {
            return;
        }
        match pending.completion {
            PendingPeerReceiveCompletion::Draft(n) => self.finish_draft(*n, Some(error)),
            PendingPeerReceiveCompletion::RouteWorker(n) => n.finish(self, Some(error)),
            PendingPeerReceiveCompletion::ReviewNotice { source, call_id } => {
                if self.review_tool_matches(&source, &call_id)
                    && self.review_notice_matches(&source, &pending.expected_receive.message_id)
                {
                    self.fail_peer_review(&source, error);
                }
            }
            PendingPeerReceiveCompletion::Release {
                conversation_id,
                call_id,
                tool_name,
                tool_type,
            } => {
                if let Some(tau_proto::PeerMessageReview::Released { source }) =
                    &pending.expected_receive.peer_review
                    && self.review_tool_matches(source, &call_id)
                {
                    self.peer_messaging.reviews.remove(source);
                }
                if self.has_deferred_tool_cancellation(&conversation_id, &call_id) {
                    return;
                }
                let display = match &pending.expected_receive.peer_review {
                    Some(tau_proto::PeerMessageReview::Released { source }) => {
                        let mut display = crate::peer_review_release_display(source);
                        display.status = tau_proto::ToolUseStatus::Error;
                        display.status_text = error.lines().next().unwrap_or("err").to_owned();
                        Some(display)
                    }
                    _ => None,
                };
                self.finish_harness_owned_tool_with_display_error(
                    &conversation_id,
                    call_id,
                    tool_name,
                    tool_type,
                    error.to_owned(),
                    None,
                    display,
                );
            }
            PendingPeerReceiveCompletion::Cli { client_id } => {
                self.fail_cli_message(&client_id, error.to_owned());
            }
            PendingPeerReceiveCompletion::Remote {
                client_id,
                request_id,
                ..
            } => {
                let _ = self.runtime_io.bus.send_to(
                    &client_id,
                    None,
                    HarnessOutputMessage::ExternalAgentMessageResult(
                        tau_proto::ExternalAgentMessageResult {
                            review_recipient: None,
                            request_id,
                            failure: Some(failure),
                            recipient_id: None,
                            started: false,
                        },
                    ),
                );
            }
            PendingPeerReceiveCompletion::Local {
                conversation_id,
                call_id,
                tool_name,
                tool_type,
                mut display,
                ..
            } => {
                if self.has_deferred_tool_cancellation(&conversation_id, &call_id) {
                    return;
                }
                display.status = tau_proto::ToolUseStatus::Error;
                display.status_text = error
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("")
                    .to_owned();
                self.finish_harness_owned_tool_with_display_error(
                    &conversation_id,
                    call_id,
                    tool_name,
                    tool_type,
                    error.to_owned(),
                    None,
                    Some(*display),
                );
            }
        }
    }

    pub(super) fn complete_pending_external_receive(&mut self, event: &Event) {
        let Some(message_id) = Self::pending_external_receive_message_id(event) else {
            return;
        };
        let Some(pending) = self
            .peer_messaging
            .pending_external_receive_acks
            .remove(message_id)
        else {
            return;
        };
        let recipient_id = pending.expected_receive.recipient_id;
        match pending.completion {
            PendingPeerReceiveCompletion::Draft(n) => self.finish_draft(*n, None),
            PendingPeerReceiveCompletion::RouteWorker(n) => n.finish(self, None),
            PendingPeerReceiveCompletion::ReviewNotice { source, call_id } => {
                if self.review_tool_matches(&source, &call_id)
                    && self.review_notice_matches(&source, &pending.expected_receive.message_id)
                {
                    self.advance_peer_review(&source);
                }
            }
            PendingPeerReceiveCompletion::Release {
                conversation_id,
                call_id,
                tool_name,
                tool_type,
            } => {
                if let Some(tau_proto::PeerMessageReview::Released { source }) =
                    &pending.expected_receive.peer_review
                    && self.review_tool_matches(source, &call_id)
                {
                    self.finish_peer_review(source, "delivered", true);
                    return;
                }
                if self.has_deferred_tool_cancellation(&conversation_id, &call_id) {
                    return;
                }
                let display = match &pending.expected_receive.peer_review {
                    Some(tau_proto::PeerMessageReview::Released { source }) => {
                        let mut display = crate::peer_review_release_display(source);
                        display.info_chips.push("committed".to_owned());
                        Some(display)
                    }
                    _ => None,
                };
                self.finish_harness_owned_tool_with_cbor_result(
                    &conversation_id,
                    call_id,
                    tool_name,
                    tool_type,
                    crate::message_committed_receipt(message_id),
                    display,
                );
            }
            PendingPeerReceiveCompletion::Cli { client_id } => {
                self.acknowledge_cli_message(&client_id, message_id.clone(), recipient_id);
            }
            PendingPeerReceiveCompletion::Remote {
                client_id,
                request_id,
                pin,
            } => {
                if let Some(generation) = pin.and_then(|p| p.selected().assignment) {
                    self.record_route_hit(generation);
                }
                let _ = self.runtime_io.bus.send_to(
                    &client_id,
                    None,
                    HarnessOutputMessage::ExternalAgentMessageResult(
                        tau_proto::ExternalAgentMessageResult {
                            review_recipient: match &pending.expected_receive.peer_review {
                                Some(tau_proto::PeerMessageReview::Pending {
                                    intended_recipient,
                                }) => Some(intended_recipient.clone()),
                                _ => None,
                            },
                            request_id,
                            failure: None,
                            recipient_id: Some(recipient_id),
                            started: pending.started,
                        },
                    ),
                );
            }
            PendingPeerReceiveCompletion::Local {
                conversation_id,
                call_id,
                tool_name,
                tool_type,
                sender_id,
                message,
                display,
                ..
            } => {
                let cancel_owns_terminal =
                    self.has_deferred_tool_cancellation(&conversation_id, &call_id);
                if matches!(
                    pending.expected_receive.peer_review,
                    Some(tau_proto::PeerMessageReview::Outbound { .. })
                ) {
                    if cancel_owns_terminal {
                        return;
                    }
                    self.finish_harness_owned_tool_with_cbor_result(
                        &conversation_id,
                        call_id,
                        tool_name,
                        tool_type,
                        tau_proto::CborValue::Map(vec![
                            ("status".into(), "accepted_for_review".into()),
                            ("msg_id".into(), message_id.to_string().into()),
                            ("review_main".into(), recipient_id.to_string().into()),
                            ("remote_delivery".into(), "not_sent".into()),
                        ]),
                        Some(*display),
                    );
                    return;
                }
                self.publish_for_agent_from(
                    &conversation_id,
                    Some(crate::harness::harness_connection_id()),
                    Event::AgentMessageSent(tau_proto::AgentMessageSent {
                        peer_address: None,
                        review_recipient: None,
                        message_id: message_id.clone(),
                        sender_id,
                        recipient: tau_proto::AgentMessageRecipient::Agent {
                            agent_id: recipient_id.clone(),
                        },
                        kind: tau_proto::AgentMessageKind::Message,
                        sender_notice: None,
                        message,
                    }),
                );
                if cancel_owns_terminal {
                    return;
                }
                self.finish_harness_owned_tool_with_cbor_result(
                    &conversation_id,
                    call_id,
                    tool_name,
                    tool_type,
                    tau_proto::CborValue::Map(vec![
                        (
                            tau_proto::CborValue::Text("msg_id".to_owned()),
                            tau_proto::CborValue::Text(message_id.to_string()),
                        ),
                        (
                            tau_proto::CborValue::Text("recipient".to_owned()),
                            tau_proto::CborValue::Text(format!(
                                "{}/{}",
                                self.session_runtime.current_session_id, recipient_id
                            )),
                        ),
                        (
                            tau_proto::CborValue::Text("started".to_owned()),
                            tau_proto::CborValue::Bool(pending.started),
                        ),
                    ]),
                    Some(*display),
                );
            }
        }
    }

    /// Derive renderer output and settle runtime state from one committed
    /// authoritative tool terminal.
    pub(super) fn react_to_committed_tool_terminal(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: &Event,
        append_outcome: Option<&tau_core::AgentAppendOutcome>,
        completion: Option<&AgentPublishCompletion>,
    ) {
        let call_id = match event {
            Event::ProviderToolResult(result) => &result.call_id,
            Event::ProviderToolError(error) => &error.call_id,
            Event::ToolCancelled(cancelled) => &cancelled.call_id,
            Event::ToolBackgroundResult(result) => &result.call_id,
            Event::ToolBackgroundError(error) => &error.call_id,
            _ => return,
        };
        if let Event::ProviderToolResult(result) = event {
            self.apply_committed_agent_shutdown(result);
        }
        let vm_owned = self
            .tool_routing
            .tool_runtime
            .exec_inner_calls
            .contains_key(call_id);
        // Runtime-only rejection clears tracking before publishing projections.
        let (runtime_only_cid, early_signature) =
            self.take_post_commit_runtime_only_tool_cid(call_id).unzip();
        // A placeholder closes the foreground turn, not the owner query.
        if !matches!(event, Event::ProviderToolResult(result) if result.kind == ToolResultKind::BackgroundPlaceholder)
        {
            self.retire_skill_tool(call_id);
        }
        if append_outcome.is_some() {
            self.retire_native_tool_output_wakes(call_id);
        }
        if let Event::ProviderToolError(error) = event {
            let projection_cid = runtime_only_cid.clone().or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .tool_agents
                    .get(call_id)
                    .or_else(|| {
                        self.tool_routing
                            .tool_runtime
                            .peer_internal_tool_agents
                            .get(call_id)
                    })
                    .cloned()
            });
            self.publish_tool_display(
                projection_cid.as_ref(),
                source,
                Event::ToolError(error.clone()),
                append_outcome.map(|o| o.observation_id),
            );
        }
        if let Event::ProviderToolResult(result) = event {
            let projection_cid = self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(call_id)
                .or_else(|| {
                    self.tool_routing
                        .tool_runtime
                        .peer_internal_tool_agents
                        .get(call_id)
                })
                .cloned();
            self.publish_tool_result_projections(
                projection_cid.as_ref(),
                source,
                result,
                append_outcome.map(|o| o.observation_id),
            );
        }
        // A parked peer terminal can retain correlation past teardown for
        // accounting, but must not recreate the retired owner's wait tracker.
        let project_wait = self
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .get(call_id)
            .is_none_or(|owner| {
                self.agent_runtime
                    .agent_registry
                    .agents
                    .get(owner)
                    .is_some_and(|agent| !agent.dispatch.terminating)
            });
        match event {
            Event::ProviderToolResult(result)
                if result.kind == ToolResultKind::BackgroundPlaceholder =>
            {
                if !self
                    .tool_routing
                    .tool_runtime
                    .tool_agents
                    .contains_key(call_id)
                    && !self
                        .tool_routing
                        .tool_runtime
                        .peer_internal_tool_agents
                        .contains_key(call_id)
                {
                    return;
                }
                let newly_backgrounded = self
                    .tool_routing
                    .tool_runtime
                    .tool_turn
                    .mark_backgrounded(call_id);
                if !newly_backgrounded
                    && !self
                        .tool_routing
                        .tool_runtime
                        .tool_turn
                        .is_backgrounded(call_id)
                {
                    return;
                }
                if project_wait {
                    self.record_wait_tool_result(result, None);
                }
                self.on_placeholder_committed(call_id, newly_backgrounded);
                return;
            }
            _ => {}
        }
        if vm_owned {
            if self.print_child_owner(call_id).is_some() {
                let outcome = match event {
                    Event::ProviderToolResult(_) => Ok(()),
                    Event::ProviderToolError(error) => Err(
                        super::image_admission::print_failure_message(&error.message),
                    ),
                    _ => Err("media preparation failed"),
                };
                self.runtime_io.codemode.finish_print(call_id, outcome);
            }
            // Runtime-only reports retain normal terminal and UI facts, but
            // never become a wait receipt, loop signature, or model
            // continuation.
            if self.is_running_tool_call(call_id) {
                self.finish_harness_owned_tool_tracking(call_id);
            }
            self.release_disconnect_terminal_batch_after_commit(call_id, None);
            return;
        }
        let Some(append_outcome) = append_outcome else {
            let disconnect_batch_pending = self
                .runtime_io
                .publication
                .disconnect_terminals
                .contains(call_id);
            let runtime_cid = runtime_only_cid.clone().or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .tool_agents
                    .get(call_id)
                    .or_else(|| {
                        self.tool_routing
                            .tool_runtime
                            .peer_internal_tool_agents
                            .get(call_id)
                    })
                    .cloned()
            });
            match event {
                Event::ProviderToolResult(result) => {
                    if project_wait {
                        self.record_wait_tool_result(result, None);
                    }
                    // Direct peer waits publish a runtime-only terminal, so no
                    // durable settlement will commit their reservations.
                    if result.kind == tau_proto::ToolResultKind::Final
                        && result.tool_name.as_str() == super::subagents_tool::WAIT_TOOL_NAME
                        && let Some(owner) = self
                            .tool_routing
                            .tool_runtime
                            .peer_internal_tool_agents
                            .get(call_id)
                            .cloned()
                    {
                        self.commit_exact_all_wait_terminal(&owner, call_id);
                    }
                    if let Some(cid) = self
                        .tool_routing
                        .tool_runtime
                        .tool_agents
                        .get(call_id)
                        .or_else(|| {
                            self.tool_routing
                                .tool_runtime
                                .peer_internal_tool_agents
                                .get(call_id)
                        })
                        .cloned()
                    {
                        if self
                            .tool_routing
                            .tool_runtime
                            .self_compaction_results_without_progress
                            .remove(call_id)
                        {
                            self.record_self_compaction_loop_signature(&cid);
                        } else {
                            self.reset_loop_guard_for_progress(&cid);
                        }
                    }
                    self.finish_non_durable_tool_tracking_after_terminal(call_id);
                }
                Event::ProviderToolError(error) => {
                    if let Some(cid) = runtime_only_cid.clone().or_else(|| {
                        self.tool_routing
                            .tool_runtime
                            .tool_agents
                            .get(call_id)
                            .or_else(|| {
                                self.tool_routing
                                    .tool_runtime
                                    .peer_internal_tool_agents
                                    .get(call_id)
                            })
                            .cloned()
                    }) {
                        self.record_settled_tool_failure(&cid, error, early_signature.flatten());
                    }
                    if project_wait {
                        self.record_wait_tool_error(error, None);
                    }
                    if runtime_only_cid.is_none() {
                        if disconnect_batch_pending {
                            self.finish_non_durable_disconnect_tool_tracking(call_id);
                        } else {
                            self.finish_non_durable_tool_tracking_after_terminal(call_id);
                        }
                    }
                }
                Event::ToolCancelled(_) => {
                    if project_wait && let Some(cid) = &runtime_cid {
                        self.record_wait_tool_cancelled(
                            cid,
                            &HashSet::from([call_id.clone()]),
                            None,
                        );
                    }
                    self.finish_harness_owned_tool_tracking(call_id);
                }
                _ => {}
            }
            self.release_disconnect_terminal_batch_after_commit(call_id, runtime_cid);
            return;
        };
        let Some(cid) = runtime_only_cid.clone().or_else(|| {
            self.tool_routing
                .tool_runtime
                .tool_agents
                .get(call_id)
                .or_else(|| {
                    self.tool_routing
                        .tool_runtime
                        .peer_internal_tool_agents
                        .get(call_id)
                })
                .cloned()
        }) else {
            return;
        };
        if let Event::ToolBackgroundResult(result) = event {
            let Some(pending) = self
                .tool_routing
                .tool_runtime
                .pending_background_completions
                .get(call_id)
                .copied()
            else {
                return;
            };
            if pending
                .terminal
                .is_some_and(|terminal| terminal != append_outcome.observation_id)
                || !matches!(pending.terminal_kind, PendingBackgroundTerminalKind::Result)
            {
                return;
            }
            self.tool_routing
                .tool_runtime
                .pending_background_completions
                .remove(call_id);
            self.finish_tool_call_runtime_state(call_id.as_str());
            self.publish_tool_display(
                Some(&cid),
                source,
                Event::ToolBackgroundResultDisplay(tau_proto::ToolBackgroundResultDisplay::from(
                    result,
                )),
                Some(append_outcome.observation_id),
            );
            self.record_wait_background_result(&cid, result, Some(append_outcome.observation_id));
            let self_compaction_without_progress = self
                .tool_routing
                .tool_runtime
                .self_compaction_results_without_progress
                .contains(call_id);
            self.finish_committed_background_completion(
                &cid,
                call_id,
                append_outcome.observation_id,
                pending.mode,
                true,
            );
            if self_compaction_without_progress {
                self.tool_routing
                    .tool_runtime
                    .self_compaction_results_without_progress
                    .remove(call_id);
                self.record_self_compaction_loop_signature(&cid);
            }
            return;
        }
        if let Event::ToolBackgroundError(error) = event {
            let Some(pending) = self
                .tool_routing
                .tool_runtime
                .pending_background_completions
                .get(call_id)
                .copied()
            else {
                return;
            };
            if pending
                .terminal
                .is_some_and(|terminal| terminal != append_outcome.observation_id)
                || !matches!(
                    pending.terminal_kind,
                    PendingBackgroundTerminalKind::Error(_)
                )
            {
                return;
            }
            self.tool_routing
                .tool_runtime
                .pending_background_completions
                .remove(call_id);
            self.finish_tool_call_runtime_state(call_id.as_str());
            if error.restart_repair {
                self.queue_background_repair_notice(&cid, call_id);
            }
            self.record_wait_background_error(
                &cid,
                error,
                Some(append_outcome.observation_id),
                match pending.terminal_kind {
                    PendingBackgroundTerminalKind::Error(outcome) => outcome,
                    PendingBackgroundTerminalKind::Result => return,
                },
            );
            self.finish_committed_background_completion(
                &cid,
                call_id,
                append_outcome.observation_id,
                pending.mode,
                false,
            );
            return;
        }

        // Cancellation and restart repair can skip normal tool continuation.
        // Resolve drained input before teardown drops the owner or runs the
        // queue.
        if append_outcome.folded_node_id.is_some() {
            self.resolve_materialized_message_wakes(&cid);
        }
        self.tool_routing
            .tool_runtime
            .pending_cancellation_observations
            .remove(call_id);
        if !matches!(event, Event::ToolCancelled(_))
            && let Some(settlement) = self
                .tool_routing
                .tool_runtime
                .take_wait_settlement_for_terminal(call_id, append_outcome.observation_id)
        {
            if matches!(event, Event::ProviderToolResult(_))
                && matches!(
                    settlement.outcome,
                    tau_proto::ToolWaitOutcome::CompletionsDelivered { .. }
                )
            {
                self.commit_exact_all_wait_terminal(&cid, call_id);
            }
            self.append_best_effort_observation(
                &cid,
                tau_proto::ObservationId::random(),
                Event::AgentToolWaitSettled(tau_proto::AgentToolWaitSettled {
                    wait_observation: settlement.wait_observation,
                    wait_call: settlement.wait_call,
                    registration: settlement.registration,
                    wait_terminal: append_outcome.observation_id,
                    outcome: settlement.outcome,
                }),
            );
        }
        match event {
            Event::ProviderToolResult(result) => {
                let self_compaction = self
                    .tool_routing
                    .tool_runtime
                    .self_compaction_results_without_progress
                    .remove(call_id);
                if !self.tool_round_is_off_branch(&cid, call_id) {
                    if self_compaction {
                        self.record_self_compaction_loop_signature(&cid);
                    } else {
                        self.reset_loop_guard_for_progress(&cid);
                    }
                }
                self.record_wait_tool_result(result, Some(append_outcome.observation_id));
            }
            Event::ProviderToolError(error) => {
                self.record_settled_tool_failure(&cid, error, early_signature.flatten());
                self.record_wait_tool_error(error, Some(append_outcome.observation_id));
            }
            Event::ToolCancelled(_) => {
                self.record_wait_tool_cancelled(
                    &cid,
                    &HashSet::from([call_id.clone()]),
                    Some((call_id, append_outcome.observation_id)),
                );
            }
            _ => unreachable!("terminal variants handled above"),
        }

        if runtime_only_cid.is_some() {
            return;
        }

        if self
            .runtime_io
            .publication
            .disconnect_terminals
            .contains(call_id)
        {
            self.finish_tool_call_runtime_state(call_id.as_str());
            self.clear_tool_call_tracking(call_id.as_str());
            self.release_disconnect_terminal_batch_after_commit(call_id, Some(cid));
            return;
        }

        let deferred_teardown = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .is_some_and(|agent| {
                agent.dispatch.terminating || agent.dispatch.pending_cancel.is_some()
            });
        if deferred_teardown {
            self.finish_tool_call_runtime_state(call_id.as_str());
            self.clear_tool_call_tracking(call_id.as_str());
            let foreground_remains =
                self.tool_routing
                    .tool_runtime
                    .tool_agents
                    .iter()
                    .any(|(pending, owner)| {
                        owner == &cid
                            && !self
                                .tool_routing
                                .tool_runtime
                                .tool_turn
                                .is_backgrounded(pending)
                    });
            if !foreground_remains {
                if self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .is_some_and(|agent| agent.dispatch.terminating)
                {
                    self.finish_cancel_delegate_side_conversation(&cid);
                } else {
                    self.finalize_cancelled_tool_turn(&cid);
                }
            }
        } else {
            if self
                .tool_routing
                .tool_runtime
                .peer_internal_tool_agents
                .contains_key(call_id)
            {
                self.finish_harness_owned_tool_tracking(call_id);
            } else {
                if let Event::ProviderToolResult(_) = event
                    && let Some(AgentPublishCompletion::ToolTerminal {
                        call_id: owner,
                        finish: Some(request),
                        ..
                    }) = completion
                    && owner == call_id
                    && let Some(answer) = self.prepare_exec_final(&cid, call_id, request)
                {
                    self.finish_tool_call_runtime_state(call_id.as_str());
                    self.clear_tool_call_tracking(call_id.as_str());
                    self.drain_pending_tool_invocations_or_report();
                    self.publish_event_for_agent_with_completion(
                        &cid,
                        None,
                        Event::AgentExecFinal(answer),
                        Some(AgentPublishCompletion::ExecFinal {
                            vm: request.vm.clone(),
                            threshold: request.threshold,
                            status_available: request.status_available,
                        }),
                        false,
                    );
                    return;
                }
                self.on_tool_call_complete(call_id.as_str());
                self.clear_tool_call_tracking(call_id.as_str());
                if self.repair_closed_foreground_tool_turn(&cid, call_id) {
                    self.try_advance_queue();
                }
            }
        }
    }

    /// Release scheduler advancement after one disconnect-synthesized canonical
    /// foreground terminal commits.
    pub(super) fn release_disconnect_terminal_batch_after_commit(
        &mut self,
        call_id: &ToolCallId,
        cid: Option<AgentId>,
    ) {
        let Some(last) = self
            .runtime_io
            .publication
            .disconnect_terminals
            .remove(call_id)
        else {
            return;
        };
        if last {
            self.drain_pending_tool_invocations_or_report();
        }
        // The round tracks its own remaining calls. A rejected terminal on
        // another agent's journal might never commit, even in this batch.
        if let Some(cid) = cid {
            self.maybe_complete_agent_turn_for(&cid, call_id.as_str());
            self.repair_closed_foreground_tool_turn(&cid, call_id);
        }
        if last {
            self.drain_publish_idle_dispatches();
            self.try_advance_queue();
        }
    }

    /// Clear one non-durable disconnect terminal without draining scheduler
    /// work before the complete disconnect batch commits.
    pub(super) fn finish_non_durable_disconnect_tool_tracking(&mut self, call_id: &ToolCallId) {
        if let Some(cid) = self
            .tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .get(call_id)
            .cloned()
        {
            self.tool_routing
                .tool_runtime
                .tool_turn
                .mark_complete(call_id);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.execution.tools_in_flight = agent.execution.tools_in_flight.saturating_sub(1);
            }
            self.emit_agent_stats_updated(&cid);
        } else {
            self.finish_tool_call_runtime_state(call_id.as_str());
        }
        self.clear_tool_call_tracking(call_id.as_str());
    }

    /// Settle and retain attribution for a runtime-only terminal mode before
    /// deriving its transient projection from the committed canonical event.
    pub(super) fn take_post_commit_runtime_only_tool_cid(
        &mut self,
        call_id: &ToolCallId,
    ) -> Option<(AgentId, Option<String>)> {
        if !self
            .tool_routing
            .tool_runtime
            .post_commit_runtime_only_tool_terminals
            .remove(call_id)
        {
            return None;
        }
        let cid = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .get(call_id)
            .or_else(|| {
                self.tool_routing
                    .tool_runtime
                    .peer_internal_tool_agents
                    .get(call_id)
            })
            .cloned()?;
        let signature = self.take_tool_call_loop_signature(&cid, call_id);
        self.finish_tool_call_runtime_state(call_id.as_str());
        self.clear_tool_call_tracking(call_id.as_str());
        Some((cid, signature))
    }

    /// Settle one non-journal terminal after its canonical event commits.
    pub(super) fn finish_non_durable_tool_tracking_after_terminal(&mut self, call_id: &ToolCallId) {
        if self
            .tool_routing
            .tool_runtime
            .post_commit_runtime_only_tool_terminals
            .remove(call_id)
        {
            self.finish_tool_call_runtime_state(call_id.as_str());
            self.clear_tool_call_tracking(call_id.as_str());
        } else {
            self.finish_harness_owned_tool_tracking(call_id);
        }
    }

    /// Publish raw non-UI and payload-free UI views of one committed provider
    /// result.
    pub(super) fn publish_tool_result_projections(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        result: &ToolResult,
        observation: Option<tau_proto::ObservationId>,
    ) {
        let generic = Event::ToolResult(ToolResult {
            captured_output: result.captured_output.clone(),
            call_id: result.call_id.clone(),
            tool_name: result.tool_name.clone(),
            tool_type: result.tool_type,
            result: result.result.clone(),
            presentation: result.presentation,
            provider_content: Vec::new(),
            kind: result.kind,
            display: result.display.clone(),
            originator: result.originator.clone(),
        });
        let display = Event::ToolResultDisplay(tau_proto::ToolResultDisplay::from(result));
        match cid {
            Some(cid) => self.publish_for_agent_from(cid, source, generic),
            None => self.publish_event(source, generic),
        }
        self.publish_tool_display(cid, source, display, observation);
    }

    /// The durable start takes over covered activations even if cancellation
    /// or a preflight failure suppresses provider dispatch.
    fn transfer_compaction_activations(
        &mut self,
        cid: &AgentId,
        started: &tau_proto::AgentStandaloneCompactionStarted,
    ) {
        let Some(resume_through) = started.resume_through else {
            return;
        };
        // A compact start can also take over the same ordinary
        // work after a checkpoint hit Full. Do not re-plan that
        // rejected attempt beside the transaction's continuation.
        if self
            .runtime_io
            .publication
            .capacity_rejected_activations
            .get(cid)
            .is_some_and(|owner| {
                owner.agent_id == started.agent_id
                    && self
                        .session_runtime
                        .agent_store
                        .agent(started.agent_id.as_str())
                        .is_some_and(|tree| tree.is_ancestor_head(owner.through, resume_through))
            })
        {
            self.runtime_io
                .publication
                .capacity_rejected_activations
                .remove(cid);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.pending_replay_activation = false;
            }
        }
        self.acknowledge_deferred_activations_through(cid, resume_through);
        // Transfer the trigger, not message custody. Fresh input or
        // an explicit flush can still deliver these wakes at a
        // checkpoint.
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && !agent.dispatch.pending_message_wakes.is_empty()
            && let Some(tree) = self
                .session_runtime
                .agent_store
                .agent(started.agent_id.as_str())
        {
            let covered = tree
                .branch_node_ids_from(resume_through.as_option())
                .into_iter()
                .collect::<HashSet<_>>();
            for wake in &mut agent.dispatch.pending_message_wakes {
                if wake.node_id.is_some_and(|node| covered.contains(&node)) {
                    wake.delivery_schedule =
                        Some(path_crate_agent::DeliverySchedule::passive(Instant::now()));
                }
            }
        }
    }

    /// Run post-commit reactions after semantic persistence and observer
    /// delivery. Agent dispatch therefore sees the just-folded semantic state.
    pub(super) fn react_to_committed_event(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: &Event,
        append_outcome: Option<&tau_core::AgentAppendOutcome>,
        received_at: Option<Instant>,
        tool_cancellation_expiry: bool,
        completion: Option<&AgentPublishCompletion>,
    ) {
        self.observe_live_ui_alert(event);
        if append_outcome.is_some() {
            self.observe_delegate_work(event);
        }
        if let Event::ProviderResponseFinished(response) = event {
            // Completion reducers may synchronously prepare a continuation
            // before the terminal publisher returns to its normal cleanup.
            // Retire only this prompt's consumed grant before those reducers,
            // so it cannot masquerade as fresh capacity for the successor.
            self.release_provider_attempt_tracking(&response.agent_prompt_id);
        }
        if let Event::ToolCancellationScheduled(schedule) = event {
            self.commit_tool_cancellation_schedule(schedule);
        }
        if let Event::ToolCancelRequest(cancel) = event {
            use crate::codemode::CancelledWork;
            self.cancel_retained_start(&cancel.target_call_id);
            match self.runtime_io.codemode.cancel(&cancel.target_call_id) {
                Some(CancelledWork::Queued(owner)) => {
                    self.settle_exec(
                        owner,
                        Ok(String::new()),
                        true,
                        Vec::new(),
                        Default::default(),
                    );
                }
                // Even on expiry the interrupted callback has no consumer.
                // Retire only harness verification, never the utility itself.
                Some(CancelledWork::Print(child)) => self.cancel_tool_image_admission(&child),
                None => {}
            }
            if !tool_cancellation_expiry {
                self.cancel_tool_image_admission(&cancel.target_call_id);
            }
            if let Some(cid) = self.retire_skill_tool(&cancel.target_call_id)
                && self.is_running_tool_call(&cancel.target_call_id)
            {
                self.publish_internal_tool_cancellation(&cid, &cancel.target_call_id);
            }
        }
        if let Event::AgentDisplayNameSet(name) = event {
            self.project_committed_agent_display_name(name);
        }
        if let Event::AgentPromptStarted(start) = event
            && let Some(turn) = &start.outer_turn_id
        {
            self.materialize_direct_input_notices(start, turn);
        }
        if let Event::AgentPromptSubmitted(prompt) = event
            && prompt.submission_source == tau_proto::PromptSubmissionSource::HumanUi
            && !prompt.message_class.is_internal()
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(prompt.agent_id.as_str()))
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
        {
            // Change live branch authority only after the authenticated prompt
            // crossed semantic persistence. A rejected append must leave the
            // creation query in control.
            agent.identity.originator = tau_proto::PromptOriginator::User;
            agent.identity.source_connection = None;
        }
        if let Event::AgentPassiveContextAppended(output) = event
            && output.inference_activation
            && let Some(outcome) = append_outcome
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(output.agent_id.as_str()))
        {
            self.activate_committed_fact(
                &cid,
                outcome,
                event,
                received_at.unwrap_or_else(Instant::now),
                path_crate_agent::PendingMessageWakeSource::ExtensionOutput {
                    durable_event_seq: outcome.seq,
                },
                tau_proto::ActivationKind::Other,
            );
        }
        self.react_to_committed_tool_terminal(source, event, append_outcome, completion);
        if let Event::AgentExecFinal(answer) = event
            && let Some(AgentPublishCompletion::ExecFinal {
                status_available, ..
            }) = completion
        {
            self.complete_exec_final(answer, *status_available);
        }
        if let Event::ToolOutputUpdated(update) = event {
            if let Some(outcome) = append_outcome {
                self.activate_tool_output(update, outcome);
            }
            self.finish_tool_output_update(update);
        }
        if let Event::ProviderStandaloneExecutionAccounted(accounted) = event {
            self.fold_committed_standalone_accounting(accounted, source, true);
        }
        if let Event::ProviderStandaloneExecutionAccountingCorrected(corrected) = event {
            self.fold_committed_standalone_accounting_correction(corrected, source, true);
        }
        if let Event::AgentManualCompactionRequested(requested) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(requested.target_agent_id.as_str()))
        {
            if !requested.is_ui_request() {
                if let Some(staged) = self
                    .prompt_coordination
                    .compaction_runtime
                    .remove_pending_model_acceptance(&ManualCompactionRequestKey::for_request(
                        requested,
                    ))
                {
                    let source = staged.request.required_tool_source();
                    let call_id = source.initiating_tool_call_id.clone();
                    let self_request = source.resume_inference;
                    self.prompt_coordination
                        .compaction_runtime
                        .accepted_manual_tools
                        .insert(
                            ManualCompactionRequestKey::for_request(requested),
                            AcceptedManualCompactionTool {
                                request: requested.clone(),
                                visible_tool_name: staged.visible_tool_name,
                                awaiting_restore_discovery: false,
                                closed_round_waiting: false,
                            },
                        );
                    if self
                        .tool_routing
                        .tool_runtime
                        .tool_turn
                        .begin_backgrounding(&call_id)
                    {
                        self.observe_tool_backgrounded(&call_id);
                        self.publish_internal_background_placeholder(
                            &call_id,
                            manual_compaction_acknowledgement(requested),
                        );
                    }
                    if !self_request {
                        self.start_accepted_manual_compaction(
                            &cid,
                            &ManualCompactionRequestKey::for_request(requested),
                        );
                    }
                }
                return;
            }
            if let Some(accepted) = self
                .prompt_coordination
                .compaction_runtime
                .remove_pending_ui_acceptance(&ManualCompactionRequestKey::for_request(requested))
            {
                self.prompt_coordination
                    .compaction_runtime
                    .accepted_manual_tools
                    .insert(ManualCompactionRequestKey::for_request(requested), accepted);
            }
            self.prompt_coordination
                .compaction_runtime
                .pending_ui_acknowledgements
                .remove(&ManualCompactionRequestKey::for_request(requested));
            self.continue_committed_ui_compaction(&cid, requested.target_agent_id.clone());
        }
        if let Event::ProviderResponseFinished(response) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(response.agent_id.as_str()))
        {
            self.retire_committed_supersession(&cid, &response.agent_prompt_id);
        }
        if let Event::ProviderResponseFinished(response) = event
            && let Some(decision) = &response.automatic_compaction_decision
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(response.agent_id.as_str()))
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
        {
            agent
                .turn
                .automatic_compaction
                .record_decision(decision.transaction_id.clone());
        }
        if let Event::AgentPromptTerminated(terminated) = event
            && let Some(decision) = &terminated.automatic_compaction_decision
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(terminated.agent_id.as_str()))
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
        {
            agent
                .turn
                .automatic_compaction
                .record_decision(decision.transaction_id.clone());
        }
        let mut advance_queue_after_finish = false;
        if let Event::AgentOuterTurnFinished(finished) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(finished.agent_id.as_str()))
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            && agent.turn.outer_turn.owned_id() == Some(&finished.outer_turn_id)
        {
            agent.turn.outer_turn = path_crate_agent::OuterTurnRuntimeState::None;
            agent.turn.challenge_branch = None;
            advance_queue_after_finish = std::mem::take(&mut agent.turn.advance_queue_after_finish);

            agent.turn.finished_normally = agent.turn.terminal_notice_eligible
                && agent.turn.terminal_outer_turn_id.as_ref() == Some(&finished.outer_turn_id);
            agent.turn.automatic_compaction.clear_decision();
            if agent.turn.output_length_continuation.outer_turn_id()
                == Some(&finished.outer_turn_id)
            {
                agent.turn.output_length_continuation =
                    path_crate_agent::OutputLengthContinuationState::None;
            }
        }
        if let Event::AgentOuterTurnFinished(finished) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(finished.agent_id.as_str()))
        {
            let live_terminal = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| {
                    agent.turn.terminal_outer_turn_id.as_ref() == Some(&finished.outer_turn_id)
                });
            self.queue_outer_turn_finished_context_size_alerts(&cid, &finished.outer_turn_id);
            let eager = self
                .session_runtime
                .agent_store
                .agent(finished.agent_id.as_str())
                .and_then(tau_core::AgentTree::standalone_compaction_recovery);
            if let Some(tau_core::StandaloneCompactionRecovery::AwaitingAutomaticStart {
                decision,
                cut,
                finish_committed: true,
            }) = eager
            {
                self.start_eager_automatic_compaction(&cid, decision, cut);
            } else {
                use provider_closed_boundary::BoundaryOutcome;
                let outcome = self.try_start_queued_ui_compaction(&cid);
                if live_terminal && outcome == BoundaryOutcome::NoRequest {
                    self.arm_idle_compaction(&cid, Instant::now());
                }
                if outcome == BoundaryOutcome::TerminalPending {
                    // Transfer queue release to the parked UI rejection.
                    if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                        agent.turn.advance_queue_after_finish = true;
                    }
                } else if advance_queue_after_finish
                    && matches!(
                        outcome,
                        BoundaryOutcome::NoRequest | BoundaryOutcome::TerminalCommitted
                    )
                {
                    self.try_advance_queue();
                }
            }
        }
        if let Event::AgentStandaloneCompactionStarted(started) = event {
            if let tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                failed_transaction_id,
                ..
            }
            | tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
                failed_transaction_id,
            } = &started.trigger
            {
                self.prompt_coordination
                    .compaction_runtime
                    .transfer_manual_start(
                        started.agent_id.clone(),
                        failed_transaction_id.clone(),
                        started.transaction_id.clone(),
                    );
            }
            if let tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { decision_id } =
                &started.trigger
                && let Some(cid) =
                    self.runtime_agent_id_for_target_agent(Some(started.agent_id.as_str()))
                && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
                && agent
                    .turn
                    .automatic_compaction
                    .start_is_pending_for(decision_id)
            {
                agent.turn.automatic_compaction.clear_start(decision_id);
            }
            if let tau_proto::StandaloneCompactionTrigger::ManualAgentTool {
                request_id,
                caller_agent_id,
                initiating_tool_call_id,
            } = &started.trigger
            {
                let accepted = self
                    .prompt_coordination
                    .compaction_runtime
                    .accepted_manual_tools
                    .remove(&ManualCompactionRequestKey::new(
                        started.agent_id.clone(),
                        request_id.clone(),
                    ));
                self.prompt_coordination
                    .compaction_runtime
                    .record_model_tool_start(
                        started.agent_id.clone(),
                        started.transaction_id.clone(),
                        PendingManualCompactionTool {
                            request_id: request_id.clone(),
                            caller_agent_id: caller_agent_id.clone(),
                            call_id: initiating_tool_call_id.clone(),
                            tool_name: accepted.as_ref().map_or_else(
                                || ToolName::new("compact"),
                                |entry| entry.visible_tool_name.clone(),
                            ),
                            target_agent_id: started.agent_id.clone(),
                        },
                    );
            }
            if let tau_proto::StandaloneCompactionTrigger::ManualUi { request_id } =
                &started.trigger
            {
                self.prompt_coordination
                    .compaction_runtime
                    .accepted_manual_tools
                    .remove(&ManualCompactionRequestKey::new(
                        started.agent_id.clone(),
                        request_id.clone(),
                    ));
                self.prompt_coordination.compaction_runtime.record_ui_start(
                    started.agent_id.clone(),
                    started.transaction_id.clone(),
                    request_id.clone(),
                );
            }
            let durable_preflight_reason = match &started.trigger {
                tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure {
                    reason,
                    ..
                }
                | tau_proto::StandaloneCompactionTrigger::ReactivePreflightFailure {
                    reason, ..
                } => Some(*reason),
                _ => None,
            };
            let suppressed_start = self
                .prompt_coordination
                .compaction_runtime
                .take_suppressed_start(started.agent_id.clone(), started.transaction_id.clone());
            let suppressed = durable_preflight_reason.is_some() || suppressed_start.is_some();
            let cid = self.runtime_agent_id_for_target_agent(Some(started.agent_id.as_str()));
            if let Some(cid) = cid {
                self.transfer_compaction_activations(&cid, started);
                if suppressed {
                    if let Some(reason) = durable_preflight_reason {
                        let batch_parent = self
                            .selected_head_for_agent(&cid)
                            .unwrap_or(tau_proto::AgentHead::Root);
                        self.publish_event_for_agent_with_completion(
                            &cid,
                            None,
                            Event::AgentStandaloneCompactionFailed(
                                tau_proto::AgentStandaloneCompactionFailed {
                                    agent_id: started.agent_id.clone(),
                                    transaction_id: started.transaction_id.clone(),
                                    cut: started.cut,
                                    reason,
                                    resume_through: started.resume_through,
                                    context_retreat: None,
                                    output_length_continuation: None,
                                    error_category: None,
                                    incomplete_response: None,
                                },
                            ),
                            Some(AgentPublishCompletion::OwedCompactionFact {
                                batch_parent,
                                finished_prompt_to_clear: None,
                            }),
                            false,
                        );
                        return;
                    }
                    if matches!(suppressed_start, Some(SuppressedStart::Cancelled)) {
                        self.publish_event_for_agent_with_completion(
                            &cid,
                            None,
                            Event::AgentStandaloneCompactionFailed(
                                tau_proto::AgentStandaloneCompactionFailed {
                                    agent_id: started.agent_id.clone(),
                                    transaction_id: started.transaction_id.clone(),
                                    cut: started.cut,
                                    reason: tau_proto::StandaloneCompactionFailureReason::Cancelled,
                                    resume_through: started.resume_through,
                                    context_retreat: None,
                                    output_length_continuation: None,
                                    error_category: None,
                                    incomplete_response: None,
                                },
                            ),
                            Some(AgentPublishCompletion::OwedCompactionFact {
                                batch_parent: append_outcome
                                    .and_then(|outcome| outcome.folded_node_id)
                                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                                finished_prompt_to_clear: None,
                            }),
                            false,
                        );
                    }
                    return;
                }
                let reactive_off_branch = matches!(
                    started.trigger,
                    tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow { .. }
                ) && started.resume_through.is_some_and(|through| {
                    self.session_runtime
                        .agent_store
                        .agent(started.agent_id.as_str())
                        .is_some_and(|tree| {
                            !tree.is_ancestor_head(
                                through,
                                self.selected_head_for_agent(&cid)
                                    .unwrap_or(tau_proto::AgentHead::Root),
                            )
                        })
                });
                if reactive_off_branch {
                    let batch_parent = append_outcome
                        .and_then(|outcome| outcome.folded_node_id)
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                    self.publish_owed_compaction_fact(
                        &cid,
                        batch_parent,
                        Event::AgentStandaloneCompactionFailed(
                            tau_proto::AgentStandaloneCompactionFailed {
                                agent_id: started.agent_id.clone(),
                                transaction_id: started.transaction_id.clone(),
                                cut: started.cut,
                                reason: tau_proto::StandaloneCompactionFailureReason::StaleBranch,
                                resume_through: started.resume_through,
                                context_retreat: None,
                                output_length_continuation: None,
                                error_category: None,
                                incomplete_response: None,
                            },
                        ),
                    );
                    return;
                }

                // Transfer admission only once the standalone start commits.
                if self.has_initial_provider_preparation(&cid) {
                    self.release_provider_attempt_for_agent(&cid);
                }
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                    if let Some(tree) = self
                        .session_runtime
                        .agent_store
                        .agent(started.agent_id.as_str())
                    {
                        let triggers = &mut agent.dispatch.prompt_triggers;
                        triggers.start_compaction(
                            started,
                            triggers.turn_lineage(tree, agent.turn.outer_turn.owned_id()),
                        );
                    }
                    agent.dispatch.activation_dispatch =
                        path_crate_agent::ActivationDispatchState::Running {
                            id: started.transaction_id.clone(),
                            cut: started.cut,
                            resume_through: started.resume_through,
                            model: started.model.clone(),
                            branch_generation: agent.identity.branch_generation,
                            compact_prompt_id: started.compact_prompt_id.clone(),
                            active_attempt_id: started.compact_prompt_id.clone(),
                        };
                    agent.dispatch.in_flight_prompt = Some(started.compact_prompt_id.clone());
                }
                self.set_agent_turn_state(
                    &cid,
                    AgentTurnState::AgentThinking {
                        agent_prompt_id: started.compact_prompt_id.clone(),
                    },
                );
                self.dispatch_prompt_after_publish_idle(&cid);
                self.project_reactive_compaction_watch_state(&cid, &started.transaction_id);
            }
        }
        if let Event::AgentStandaloneCompactionFailed(failed) = event
            && failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(failed.agent_id.as_str()))
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            && agent
                .turn
                .automatic_compaction
                .start_is_pending_for(&failed.transaction_id)
        {
            agent
                .turn
                .automatic_compaction
                .clear_start(&failed.transaction_id);
        }
        if let Event::AgentStandaloneCompactionFailed(failed) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(failed.agent_id.as_str()))
            && let Some(tree) = self
                .session_runtime
                .agent_store
                .agent(failed.agent_id.as_str())
            && tree
                .pending_compaction_successor(&failed.transaction_id)
                .is_some()
        {
            if let Some(plan) = failed.context_retreat.clone() {
                self.start_context_retreat_from_plan(&cid, failed, plan);
                return;
            }
            if let Some(plan) = failed.output_length_continuation.clone()
                && let Some(started) = tree
                    .standalone_compaction_start(&failed.transaction_id)
                    .cloned()
            {
                self.start_local_summary_continuation(&cid, failed, &started, plan);
                return;
            }
        }
        if let Event::AgentManualCompactionRequestFailed(failed) = event
            && let Some(pending) = self
                .prompt_coordination
                .compaction_runtime
                .accepted_manual_tools
                .remove(&ManualCompactionRequestKey::new(
                    failed.target_agent_id.clone(),
                    failed.request_id.clone(),
                ))
        {
            if let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(failed.target_agent_id.as_str()))
            {
                if pending.request.is_ui_request()
                    && let Some(owner) = self
                        .runtime_io
                        .publication
                        .capacity_rejected_activations
                        .get(&cid)
                    && let Some(agent) = self.agent_runtime.agent_registry.agents.get(&cid)
                {
                    // The terminal may have been intercepted after the only
                    // capacity edge. Resume its waiting owner on a fresh stack;
                    // synchronous progress invalidates this exact prompt id.
                    let _ = self.runtime_io.tx.send(HarnessEvent::Command(
                        HarnessCommand::RecheckReleasedCheckpoint {
                            cid: cid.clone(),
                            incarnation: agent.identity.runtime_incarnation,
                            prompt_id: owner.agent_prompt_id.clone(),
                        },
                    ));
                }
                self.prompt_coordination
                    .compaction_runtime
                    .rejected_ui_boundary_facts
                    .remove(&cid);
                if pending.request.is_ui_request()
                    && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
                    && std::mem::take(&mut agent.turn.advance_queue_after_finish)
                {
                    self.try_advance_queue();
                }
            }
            if pending.request.is_ui_request() {
                // The durable request terminal is the complete UI-visible
                // result.
            } else if pending.request.required_tool_source().resume_inference {
                let call_id = pending
                    .request
                    .required_tool_source()
                    .initiating_tool_call_id
                    .clone();
                let prompt =
                    self_compaction_terminal_pending_prompt(tau_proto::SelfCompactionTerminal {
                        request_id: pending.request.request_id.clone(),
                        tool_call_id: call_id.clone(),
                        transaction_id: None,
                        outcome: tau_proto::SelfCompactionTerminalOutcome::RequestFailed {
                            reason: failed.reason,
                        },
                    });
                self.finish_prebuilt_internal_tool_error_with_mode(
                    ToolError {
                        captured_output: None,
                        presentation: Default::default(),
                        call_id: call_id.clone(),
                        tool_name: pending.visible_tool_name,
                        tool_type: tau_proto::ToolType::Function,
                        message: manual_request_failure_message(failed.reason).to_owned(),
                        details: None,
                        display: None,
                        originator: PromptOriginator::User,
                    },
                    BackgroundCompletionPromptMode::DoNotQueue,
                );

                if let Some(cid) = self.runtime_agent_id_for_target_agent(Some(
                    pending
                        .request
                        .required_tool_source()
                        .caller_agent_id
                        .as_str(),
                )) {
                    self.consume_wait_background_completion(&cid, &call_id);
                    if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                        agent.dispatch.pending_prompts.push_back(prompt);
                    }
                    if pending.closed_round_waiting && !self.agent_shutdown_requested() {
                        let off_branch = self.tool_round_is_off_branch(&cid, &call_id);
                        self.continue_closed_tool_round(&cid, off_branch);
                    }
                }
            } else {
                self.finish_manual_compaction_tool_with_error(
                    pending
                        .request
                        .required_tool_source()
                        .initiating_tool_call_id
                        .clone(),
                    pending.visible_tool_name,
                    manual_request_failure_message(failed.reason),
                    false,
                );
            }
        }
        if let Event::AgentManualCompactionRequestSatisfied(satisfied) = event {
            if let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(satisfied.target_agent_id.as_str()))
            {
                self.prompt_coordination
                    .compaction_runtime
                    .rejected_ui_boundary_facts
                    .remove(&cid);
            }
            self.prompt_coordination
                .compaction_runtime
                .accepted_manual_tools
                .remove(&ManualCompactionRequestKey::new(
                    satisfied.target_agent_id.clone(),
                    satisfied.request_id.clone(),
                ));
        }
        if let Event::AgentStandaloneCompactionFailed(failed) = event {
            self.settle_final_compaction_failure(failed, source);
            return;
        }
        if let Event::AgentCompacted(compacted) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(compacted.agent_id.as_str()))
        {
            // A retry executes under a distinct prompt ID, while AgentCompacted
            // names the transaction's original compact prompt. Retire the
            // completed episode's grant before synchronous resumed inference
            // asks for its own admission.
            let completed_attempt = self
                .prompt_coordination
                .provider_admission
                .pending
                .get(&cid)
                .filter(|pending| {
                    pending.request.agent_id == compacted.agent_id
                        && pending.request.episode_id == compacted.compact_prompt_id
                        && pending.request.operation
                            == tau_proto::PromptOperation::StandaloneCompaction
                })
                .map(|pending| pending.request.agent_prompt_id.clone());
            if let Some(prompt_id) = completed_attempt {
                self.release_provider_attempt_tracking(&prompt_id);
            }
            self.retire_retained_compaction_outcome(
                &cid,
                &compacted.agent_id,
                &compacted.transaction_id,
            );
            self.clear_finished_response_prompt_route(&compacted.compact_prompt_id);
            self.clear_prompt_tool_snapshot(&compacted.compact_prompt_id);
            self.prompt_coordination
                .compaction_runtime
                .remove_ui_start(compacted.agent_id.clone(), compacted.transaction_id.clone());
            self.clear_agent_context_usage(&cid);
            self.begin_new_agent_context(&cid);
            if let Some(request) = self
                .prompt_coordination
                .compaction_runtime
                .accepted_manual_tools
                .values()
                .find(|accepted| {
                    accepted.request.is_ui_request()
                        && accepted.request.target_agent_id == compacted.agent_id
                        && accepted.request.ui_source().is_some_and(|source| {
                            source
                                .eligible_automatic_transaction_id
                                .as_ref()
                                .and_then(|id| {
                                    self.session_runtime
                                        .agent_store
                                        .agent(compacted.agent_id.as_str())?
                                        .automatic_compaction_satisfying_ui_request(id)
                                })
                                == Some(&compacted.transaction_id)
                        })
                })
                .map(|accepted| accepted.request.clone())
            {
                let batch_parent = append_outcome
                    .and_then(|outcome| outcome.folded_node_id)
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                self.satisfy_accepted_ui_compaction(
                    &cid,
                    batch_parent,
                    &request,
                    &compacted.transaction_id,
                );
            }
        }
        if let Event::AgentCompacted(compacted) = event
            && let Some(pending) = self
                .prompt_coordination
                .compaction_runtime
                .take_model_tool_start(compacted.agent_id.clone(), compacted.transaction_id.clone())
        {
            let self_request = pending.caller_agent_id == pending.target_agent_id;
            let call_id = pending.call_id.clone();
            if self_request {
                self.tool_routing
                    .tool_runtime
                    .self_compaction_results_without_progress
                    .insert(call_id.clone());
            }
            let direct_prompt = self_request.then(|| {
                self_compaction_terminal_pending_prompt(tau_proto::SelfCompactionTerminal {
                    request_id: pending.request_id.clone(),
                    tool_call_id: pending.call_id.clone(),
                    transaction_id: Some(compacted.transaction_id.clone()),
                    outcome: tau_proto::SelfCompactionTerminalOutcome::Compacted,
                })
            });
            self.finish_prebuilt_internal_tool_result_with_mode(
                ToolResult {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: pending.call_id,
                    tool_name: pending.tool_name,
                    tool_type: tau_proto::ToolType::Function,
                    result: manual_compaction_result(
                        &pending.request_id,
                        &compacted.transaction_id,
                        (!self_request).then_some(&pending.target_agent_id),
                    ),
                    provider_content: Vec::new(),
                    kind: ToolResultKind::Final,
                    display: None,
                    originator: PromptOriginator::User,
                },
                if self_request {
                    BackgroundCompletionPromptMode::DoNotQueue
                } else {
                    BackgroundCompletionPromptMode::QueueAndAdvance
                },
            );
            if let Some(prompt) = direct_prompt
                && let Some(cid) =
                    self.runtime_agent_id_for_target_agent(Some(pending.caller_agent_id.as_str()))
            {
                self.consume_wait_background_completion(&cid, &call_id);
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                    agent.dispatch.pending_prompts.push_back(prompt);
                }
            }
        }
        if let Event::AgentCompacted(compacted) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(compacted.agent_id.as_str()))
        {
            let resume = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .and_then(|agent| match &agent.dispatch.activation_dispatch {
                    path_crate_agent::ActivationDispatchState::Running {
                        id,
                        cut,
                        resume_through,
                        ..
                    } if id == &compacted.transaction_id && *cut == compacted.cut => {
                        Some(*resume_through)
                    }
                    _ => None,
                });
            let Some(resume) = resume else {
                self.emit_info(
                    "ignoring compaction boundary that does not own the runtime transaction",
                );
                return;
            };
            self.prepare_committed_compaction_archive(&cid, &compacted.transaction_id);
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.dispatch.in_flight_prompt = None;
            }
            if resume.is_some() {
                // The next inference owns the new context's route. A selected
                // but unavailable destination must fail normally, not silently
                // fall back to the provider that produced the replacement.
                let model = self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .map(|agent| {
                        let _ = self.model_for_agent_role(agent);
                        agent
                            .identity
                            .context_model
                            .borrow()
                            .as_ref()
                            .map(|selection| selection.resolved.clone())
                            .unwrap_or_else(|| compacted.model.clone())
                    })
                    .unwrap_or_else(|| compacted.model.clone());
                let completion = AgentPublishCompletion::StandaloneContinuation {
                    transaction_id: compacted.transaction_id.clone(),
                    model,
                    activation_cut: compacted.cut,
                    batch_parent: self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(&cid)
                        .and_then(|agent| agent.identity.head)
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                    source: source.cloned(),
                    retry_prompts: Vec::new(),
                    complete_on_commit: true,
                };
                if self
                    .fold_pending_prompts_as_steered_with_completion(&cid, Some(completion.clone()))
                    == PromptFoldDisposition::Empty
                {
                    let through = self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(&cid)
                        .and_then(|agent| agent.identity.head)
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                    self.complete_agent_publish(&cid, completion, through);
                }
            } else {
                self.set_agent_turn_state(&cid, AgentTurnState::Idle);
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                    agent.dispatch.activation_dispatch =
                        path_crate_agent::ActivationDispatchState::None;
                }
                self.try_advance_queue();
            }
        }
        if let Event::AgentInferenceDispatchStarted(started) = event
            && let Some(transaction_id) = &started.transaction_id
        {
            if let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(started.agent_id.as_str()))
            {
                self.retire_reactive_compaction_watch_state(&cid, transaction_id);
            }
            self.prompt_coordination
                .compaction_runtime
                .enqueued_inference_checkpoints
                .remove(&(started.agent_id.clone(), transaction_id.clone()));
            self.prompt_coordination
                .compaction_runtime
                .capacity_rejected_inference_checkpoints
                .remove(&(started.agent_id.clone(), transaction_id.clone()));
        }
        if let Event::AgentInferenceDispatchStarted(started) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(started.agent_id.as_str()))
        {
            let checkpoint_matches = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| {
                    matches!(
                        &agent.dispatch.activation_dispatch,
                        crate::agent::ActivationDispatchState::AwaitingCheckpoint {
                            owner,
                            agent_prompt_id,
                            through,
                            dispatch,
                            ..
                        } if owner.transaction_id() == started.transaction_id.as_ref()
                            && agent_prompt_id == &started.agent_prompt_id
                            && through == &started.through
                            && started.model == dispatch.model
                            && started.operation == dispatch.operation
                            && started.activation_cut == dispatch.activation_cut
                    )
                });
            if checkpoint_matches {
                if let Some(transaction) = &started.transaction_id
                    && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
                {
                    let triggers = &mut agent.dispatch.prompt_triggers;
                    triggers.claim = Some((
                        started.agent_prompt_id.clone(),
                        triggers.compact_lineage(transaction),
                    ));
                }
                let materialization_timing = (started.operation
                    == tau_proto::PromptOperation::Inference)
                    .then(|| {
                        PromptMaterializationTiming::after_checkpoint(
                            self.prompt_coordination
                                .prompt_runtime
                                .pending_materialization_timings
                                .remove(&started.agent_prompt_id),
                        )
                    })
                    .flatten();
                let capacity_owner_matches = self
                    .runtime_io
                    .publication
                    .capacity_rejected_activations
                    .get(&cid)
                    .is_some_and(|rejected| {
                        rejected.agent_id == started.agent_id
                            && rejected.transaction_id == started.transaction_id
                            && rejected.through == started.through
                            && rejected.model == started.model
                            && rejected.operation == started.operation
                            && rejected.activation_cut == started.activation_cut
                            && rejected.output_length_continuation
                                == started.output_length_continuation
                    });
                if capacity_owner_matches {
                    self.runtime_io
                        .publication
                        .capacity_rejected_activations
                        .remove(&cid);
                    if !self
                        .runtime_io
                        .publication
                        .capacity_rejected_activations
                        .is_empty()
                    {
                        let _ = self.runtime_io.tx.send(HarnessEvent::Command(
                            HarnessCommand::SemanticPersistenceActivationRetry,
                        ));
                    }
                }
                self.acknowledge_deferred_activations_through(&cid, started.through);
                let delivered = self.acknowledge_checkpoint_wakes(
                    &cid,
                    started.through,
                    Some(&started.agent_prompt_id),
                );
                self.back_off_delivered_shell_output(delivered);
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                    let owner = match &agent.dispatch.activation_dispatch {
                        path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
                            owner,
                            ..
                        } => owner.clone(),
                        _ => unreachable!("matched awaiting checkpoint"),
                    };
                    tracing::debug!(
                        target: "tau_harness",
                        transaction_id = ?owner.transaction_id(),
                        agent_prompt_id = %started.agent_prompt_id,
                        "inference checkpoint committed"
                    );
                    agent.dispatch.activation_dispatch =
                        path_crate_agent::ActivationDispatchState::DispatchUncertain {
                            owner,
                            agent_prompt_id: started.agent_prompt_id.clone(),
                            through: started.through,
                            dispatch: crate::agent::InferenceDispatchOwnership {
                                model: started.model.clone(),
                                operation: started.operation,
                                activation_cut: started.activation_cut,
                            },
                        };
                    let inherited_owner = self
                        .session_runtime
                        .agent_store
                        .agent(started.agent_id.as_str())
                        .and_then(|tree| {
                            if started.transaction_id.is_none() {
                                tree.provider_retry_source(&started.agent_prompt_id)?;
                            }
                            tree.output_length_lineage_owner_for_prompt(&started.agent_prompt_id)
                        });
                    if let Some(owner) = inherited_owner {
                        agent.turn.activate_output_length_checkpoint(started, owner);
                    } else if matches!(
                        &agent.turn.output_length_continuation,
                        path_crate_agent::OutputLengthContinuationState::OwnerPending(continuation)
                            if continuation.plan.agent_prompt_id == started.agent_prompt_id
                    ) {
                        let path_crate_agent::OutputLengthContinuationState::OwnerPending(
                            continuation,
                        ) = std::mem::take(&mut agent.turn.output_length_continuation)
                        else {
                            unreachable!("matched owner-pending continuation");
                        };
                        agent.turn.output_length_continuation =
                            path_crate_agent::OutputLengthContinuationState::Active(continuation);
                    }
                }
                if self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .is_some_and(|agent| agent.dispatch.pending_cancel.is_some())
                {
                    if let Some(pending) = self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get_mut(&cid)
                        .and_then(|agent| agent.dispatch.pending_cancel.as_mut())
                        && pending.agent_prompt_id.is_none()
                    {
                        // Cancellation between responses had no provider job
                        // to name. The committed checkpoint now owns its exact
                        // no-delivery cancellation terminal.
                        pending.agent_prompt_id = Some(started.agent_prompt_id.clone());
                    }
                    self.finalize_canceled_in_flight_prompt(&cid);
                    return;
                }
                let _ = self.send_prompt_to_agent_for_with_timing(&cid, materialization_timing);
            }
        }
        if let Event::ProviderResponseFinished(response) = event
            && let tau_proto::OutputLengthDisposition::ContinuationTerminal {
                outer_turn_id, ..
            } = &response.output_length_disposition
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(response.agent_id.as_str()))
            && let Some(lineage_owner) = self
                .session_runtime
                .agent_store
                .agent(response.agent_id.as_str())
                .and_then(|tree| {
                    tree.output_length_lineage_owner_for_prompt(&response.agent_prompt_id)
                })
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            && matches!(
                &agent.turn.output_length_continuation,
                path_crate_agent::OutputLengthContinuationState::Active(continuation)
                    if continuation.plan.owner == lineage_owner
            )
        {
            agent.turn.output_length_continuation =
                path_crate_agent::OutputLengthContinuationState::Spent {
                    outer_turn_id: outer_turn_id.clone(),
                };
            agent.dispatch.pending_cancel = None;
            if matches!(
                response.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationTerminal {
                    outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                    ..
                }
            ) {
                agent.dispatch.clear_pending_prompts();
                agent.dispatch.pending_replay_activation = false;
            }
        }
        if let Event::ProviderResponseFinished(response) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(response.agent_id.as_str()))
            && self
                .session_runtime
                .agent_store
                .agent(response.agent_id.as_str())
                .is_some_and(|tree| {
                    tree.output_length_response_rearms_budget(&response.agent_prompt_id)
                })
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            && agent.turn.output_length_continuation.outer_turn_id()
                == agent.turn.outer_turn.owned_id()
        {
            agent.turn.output_length_continuation =
                path_crate_agent::OutputLengthContinuationState::None;
        }
        if let Event::ProviderResponseFinished(response) = event
            && matches!(
                response.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationTerminal {
                    outcome: tau_proto::OutputLengthContinuationOutcome::Failed
                        | tau_proto::OutputLengthContinuationOutcome::Cancelled
                        | tau_proto::OutputLengthContinuationOutcome::Incomplete,
                    ..
                }
            )
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(response.agent_id.as_str()))
        {
            self.invalidate_working_status_after_unsuccessful_terminal(&cid);
        }
        if let Event::ProviderResponseFinished(response) = event
            && let Some(cid) =
                self.runtime_agent_id_for_target_agent(Some(response.agent_id.as_str()))
            && self.agent_runtime.agent_registry.agents.get(&cid).is_some_and(|agent| {
                matches!(
                    &agent.dispatch.activation_dispatch,
                    crate::agent::ActivationDispatchState::DispatchUncertain { agent_prompt_id, .. }
                        if agent_prompt_id == &response.agent_prompt_id
                )
            })
        {
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.dispatch.activation_dispatch = path_crate_agent::ActivationDispatchState::None;
            }
            if response.interrupted_retry {
                if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                    agent.dispatch.in_flight_prompt = None;
                    agent.dispatch.last_prompt_id = None;
                    // Recovery still owes inference in the same outer turn.
                    // The ordinary idle transition would settle that turn.
                    agent.turn.turn_state = AgentTurnState::Idle;
                }
                self.resolve_materialized_message_wakes(&cid);
                self.discard_finished_response_prompt_tracking(&response.agent_prompt_id);
                self.project_agent_watch_provider_state(
                    &cid,
                    response.agent_prompt_id.clone(),
                    tau_proto::AgentWatchProviderState::TerminalError {
                        failure_kind: tau_proto::ProviderFailureKind::Unknown,
                        attempt: 1,
                    },
                );
                self.resume_interrupted_inference(&cid);
            }
            let local_route_failure = self
                .prompt_coordination.prompt_runtime
                .local_route_failures
                .remove(&response.agent_prompt_id);
            if local_route_failure {
                self.project_agent_watch_provider_state(
                    &cid,
                    response.agent_prompt_id.clone(),
                    tau_proto::AgentWatchProviderState::TerminalError {
                        failure_kind: response.failure_kind.unwrap_or(tau_proto::ProviderFailureKind::Unknown),
                        attempt: 1,
                    },
                );
                let is_non_tool_ext_query = self.is_non_tool_extension_query(&cid);
                match self.classify_side_conversation_terminal(
                    SideConversationTerminalClassification {
                        cid: &cid,
                        response,
                        requested_tool_calls: false,
                        is_non_tool_ext_query,
                    },
                ) {
                    ProviderTerminalPlan::SideConversation(plan) => {
                        self.reduce_side_conversation_terminal(
                            &cid,
                            EagerSideConversationTerminal {
                                plan,
                                response,
                                is_non_tool_ext_query,
                                committed_user_cancellation: false,
                                assistant_text: None,
                                tool_effect: SideConversationToolEffect::ClearPromptSnapshot,
                                source: None,
                            },
                        );
                        return;
                    }
                    ProviderTerminalPlan::Other => {}
                    ProviderTerminalPlan::StandaloneCompaction(_)
                    | ProviderTerminalPlan::ReactiveContextRecovery(_)
                    | ProviderTerminalPlan::FinalStatusGated(_)
                    | ProviderTerminalPlan::OutputLengthContinuationSource(_) => {
                        unreachable!(
                            "unrelated provider-terminal family reached restored side-conversation classification"
                        )
                    }
                }
                self.set_agent_turn_state(&cid, AgentTurnState::Idle);
                self.try_advance_queue();
            }
        }
        if let Event::AgentPromptTerminated(terminated) = event
            && append_outcome.is_some()
            && let Some(cid) = self
                .runtime_agent_id_for_target_agent(Some(terminated.agent_id.as_str()))
                .or_else(|| {
                    self.agent_runtime
                        .agent_registry
                        .agents
                        .iter()
                        .find_map(|(cid, agent)| {
                            (agent.identity.agent_id.as_deref()
                                == Some(terminated.agent_id.as_str()))
                            .then(|| cid.clone())
                        })
                })
        {
            let finish_unload = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| agent.dispatch.terminating);
            if !finish_unload
                && terminated.reason == AgentPromptTerminationReason::Canceled
                && self.owns_cancelled_prompt(&cid, terminated)
            {
                self.invalidate_working_status_after_unsuccessful_terminal(&cid);
            }
            self.prompt_coordination
                .prompt_runtime
                .operations
                .remove(&terminated.agent_prompt_id);
            self.prompt_coordination
                .prompt_runtime
                .context_limits
                .remove(&terminated.agent_prompt_id);
            self.prompt_coordination
                .prompt_runtime
                .context_size_alerts
                .remove(&terminated.agent_prompt_id);
            self.prompt_coordination
                .prompt_runtime
                .compaction_policies
                .remove(&terminated.agent_prompt_id);
            self.prompt_coordination
                .prompt_runtime
                .semantic_output
                .remove(&terminated.agent_prompt_id);
            let cancel_input = terminated.reason == AgentPromptTerminationReason::Canceled
                && !matches!(
                    completion,
                    Some(AgentPublishCompletion::LocalDispatchFailure {
                        abandoned_retry: true,
                        ..
                    })
                );
            if terminated.reason == AgentPromptTerminationReason::Canceled {
                self.prompt_coordination
                    .canceled_prompts
                    .insert(terminated.agent_prompt_id.clone());
            }
            if cancel_input {
                self.fail_pending_initial_prompts(
                    &cid,
                    tau_proto::AgentPromptFailureStage::Canceled,
                    "initial prompt was canceled",
                );
            }
            self.retire_committed_supersession(&cid, &terminated.agent_prompt_id);
            if self
                .prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .get(&cid)
                .is_some_and(|entry| {
                    matches!(
                        &entry.completion,
                        AgentPublishCompletion::UncertainSupersession {
                            agent_prompt_id,
                            ..
                        } if agent_prompt_id == &terminated.agent_prompt_id
                    )
                })
            {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .remove(&cid);
            }
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent.dispatch.activation_dispatch =
                    path_crate_agent::ActivationDispatchState::None;
                agent.dispatch.in_flight_prompt = None;
                if agent.dispatch.last_prompt_id.as_ref() == Some(&terminated.agent_prompt_id) {
                    agent.dispatch.last_prompt_id = None;
                }
                agent.dispatch.pending_cancel = None;
                agent.turn.work_status.clear_working_reminder();
                if cancel_input {
                    agent.dispatch.clear_pending_prompts();
                }
            }
            self.set_agent_turn_state(&cid, AgentTurnState::Idle);
            self.resolve_materialized_message_wakes(&cid);
            self.cancel_pending_context_claim(&cid);
            self.release_start_agent_request(&cid);
            self.remember_ephemeral_provider_prompt(&terminated.agent_prompt_id);
            if let Some(pending) = self
                .prompt_coordination
                .prompt_runtime
                .pending_stale_provider_responses
                .remove(&terminated.agent_prompt_id)
            {
                debug_assert_eq!(pending.response.agent_prompt_id, terminated.agent_prompt_id);
            }
            self.discard_finished_response_prompt_tracking(&terminated.agent_prompt_id);
            if finish_unload {
                self.remove_agent_after_prompt_closure(&cid);
                return;
            }
            self.try_advance_queue();
        }
        if matches!(
            event,
            Event::ProviderResponseFinished(_)
                | Event::ProviderToolResult(_)
                | Event::ProviderToolError(_)
        ) && let Some(agent_id) = self.agent_id_for_event(event)
            && let Some(cid) = self.runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        {
            self.resolve_materialized_message_wakes(&cid);
            self.try_advance_queue();
        }
        if let Event::SessionAgentUnloaded(unloaded) = event
            && unloaded.session_id == self.session_runtime.current_session_id
        {
            self.retire_history_load(&unloaded.agent_id);
            self.clear_agent_runtime_indicators_for_agent(&unloaded.agent_id);
            self.peer_messaging
                .peer_input_rate
                .remove(&unloaded.agent_id);
            let reason = self
                .agent_runtime
                .agent_watch
                .pending_unload_reasons
                .remove(unloaded.agent_id.as_str())
                .or_else(|| {
                    (!self
                        .agent_runtime
                        .agent_watch
                        .expected_unloads
                        .remove(unloaded.agent_id.as_str()))
                    .then_some(tau_proto::AgentWatchLifecycleReason::UnexpectedUnload)
                });
            self.retire_agent_watch_endpoint(unloaded.agent_id.as_str(), reason);
            self.agent_runtime
                .agent_registry
                .navigation_modes
                .remove(&unloaded.agent_id);
        }
        if let Event::SessionAgentUnloaded(unloaded) = event
            && let Some(cid) = self
                .agent_runtime
                .agent_registry
                .agents
                .iter()
                .find(|(_, agent)| {
                    agent.identity.agent_id.as_deref() == Some(unloaded.agent_id.as_str())
                        && agent.identity.session_id == unloaded.session_id
                })
                .map(|(cid, _)| cid.clone())
        {
            self.agent_runtime
                .agent_registry
                .session_loaded
                .remove(&unloaded.agent_id);
            self.prompt_coordination
                .context_discovery
                .retire_agent(&unloaded.agent_id);
            self.prompt_coordination
                .prompt_runtime
                .shown_tool_failure_examples
                .retain(|(agent_id, _, _)| agent_id != &cid);
            self.agent_runtime
                .agent_registry
                .agent_routes
                .remove(unloaded.agent_id.as_str());
            self.agent_runtime
                .agent_registry
                .stopped_ids
                .insert(unloaded.agent_id.clone());
            self.discard_background_completion_target_before_teardown(&cid);
            self.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .remove(&cid);
            self.runtime_io
                .publication
                .idle_dispatches
                .retain(|dispatch| dispatch.cid != cid);
            self.prompt_coordination
                .compaction_runtime
                .enqueued_inference_checkpoints
                .retain(|(agent_id, _)| agent_id != &unloaded.agent_id);
            self.prompt_coordination
                .compaction_runtime
                .capacity_rejected_inference_checkpoints
                .retain(|(agent_id, _)| agent_id != &unloaded.agent_id);
            self.tombstone_ephemeral_provider_prompts_for_agent(&cid);
            self.runtime_io
                .publication
                .capacity_rejected_activations
                .remove(&cid);
            self.tool_routing
                .tool_runtime
                .output
                .residencies
                .retain(|_, owner| owner != &cid);
            self.runtime_io.delegates.remove(&cid);
            self.runtime_io.codemode.retire_agent(&cid);
            self.agent_runtime.agent_registry.agents.remove(&cid);
            self.cancel_agent_synchronized_publications(&cid);
        }
        if let Event::SessionAgentUnloaded(unloaded) = event {
            // Teardown above removes the final discovery protection. There may
            // be no later agent write edge to trigger eviction for this lease.
            self.evict_eligible_history();
            self.finish_pending_operator_unload(unloaded);
        }
        if let Event::StartAgentResult(result) = event {
            self.notify_watchers_about_start_agent_result(result);
        }
        if let Event::AgentMessageReceived(message) = event {
            self.activate_received_agent_message(message, append_outcome, received_at);
        }
        if let Event::AgentTimerPresetsApplied(_) = event {
            self.session_runtime.pending_timer_presets.clear();
            self.session_runtime.publishing_timer_presets = false;
        }
        if let Event::SessionAgentLoaded(loaded) = event {
            self.enter_history_load_reaction(loaded);
            if loaded.main && self.main_agent_id() == Some(&loaded.agent_id) {
                self.publish_pending_timer_presets(&loaded.agent_id);
            }
            let is_current_initialization = self
                .prompt_coordination
                .context_discovery
                .pending_agents
                .get(&loaded.agent_id)
                .is_some_and(|pending| pending.initialization_id == loaded.agent_initialization_id);
            if is_current_initialization
                && self
                    .prompt_coordination
                    .context_discovery
                    .pending_agents
                    .get(&loaded.agent_id)
                    .is_some_and(|pending| pending.waiting_on.is_empty())
                && let Err(error) = self.finalize_agent_discovery(&loaded.agent_id)
            {
                self.fail_agent_initialization(&loaded.agent_id, &error.to_string());
            }
            self.finish_history_load_reaction(loaded);
            if loaded.main {
                self.complete_ui_main_demands();
            }
        }
        if let Event::AgentRuntimeUnavailable(unavailable) = event {
            self.finish_failed_operator_load(&unavailable.agent_id);
        }
        if let Event::AgentInitializationContextSet(context) = event {
            self.apply_finalized_agent_initialization_context(context);
        }
        match event {
            Event::AgentMetadataSet(set) => self.begin_workdir_discovery_refresh(
                &set.agent_id,
                &set.key,
                Some(set.value.clone()),
                set.mutation_id.clone(),
            ),
            Event::AgentMetadataUnset(unset) => {
                self.begin_workdir_discovery_refresh(&unset.agent_id, &unset.key, None, None)
            }
            _ => {}
        }
        if let Event::AgentHeadMoved(moved) = event
            && let Some(cid) = self.runtime_agent_id_for_target_agent(Some(moved.agent_id.as_str()))
        {
            self.reconcile_agent_context_usage_for_selected_branch(&cid);
            self.resolve_materialized_message_wakes(&cid);
            self.retire_abandoned_challenge(&cid);
            self.reproject_idle_output_length_budget(&cid);
            self.retain_current_capacity_rejection(&cid);
            self.retire_abandoned_response_continuation(&cid);
            self.retire_abandoned_provider_retry(&cid);
            self.reconcile_preparation_on_navigation(&cid);
            let dormant_repair = self
                .session_runtime
                .agent_store
                .agent(moved.agent_id.as_str())
                .is_some_and(|tree| tree.output_length_dormant_repair().is_some());
            if dormant_repair {
                self.repair_dormant_output_length_lineage(&cid);
                return;
            }
            self.retry_pending_agent_publish_completion(&cid);
            self.retry_standalone_inference_checkpoint(&cid);
            self.drain_publish_idle_dispatches();
            self.process_notification_delivery_deadlines_at(Instant::now());
            self.try_advance_queue();
        }
    }

    /// Check before offering a deferred steer to interceptors and again at
    /// commit, where approved retries bypass interception.
    pub(super) fn discard_stale_challenge_steer(
        &mut self,
        sync: Option<&ConversationHeadSync>,
    ) -> bool {
        let Some(sync) = sync else {
            return false;
        };
        let Some(completion @ AgentPublishCompletion::OrdinarySteer { retry_prompts, .. }) =
            sync.completion()
        else {
            return false;
        };
        let Some(PendingPromptSource::FinalChallenge { owner, .. }) =
            retry_prompts.first().map(|prompt| &prompt.source)
        else {
            return false;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(&sync.cid) else {
            return true;
        };
        if sync.session_generation != self.session_runtime.current_session_generation
            || agent.dispatch.terminating
        {
            return true;
        }
        if agent
            .turn
            .challenge_branch
            .is_some_and(|branch| branch.response == *owner)
        {
            return false;
        }
        // Preserve any unrelated retry suffix or coalesced successor.
        let through = self
            .selected_head_for_agent(&sync.cid)
            .unwrap_or(tau_proto::AgentHead::Root);
        self.complete_agent_publish(&sync.cid, completion.clone(), through);
        true
    }

    /// Navigation can separate a response, its individual steers and the
    /// successor checkpoint. A committed steer owns a separate activation:
    /// it stays dormant on its branch, just as it would on cold replay.
    fn retire_abandoned_challenge(&mut self, cid: &AgentId) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return;
        };
        let Some(branch) = agent.turn.challenge_branch else {
            return;
        };
        if !self.owner_node_is_off_branch(cid, |_| branch.through.as_option()) {
            return;
        }
        let agent = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .expect("loaded agent");
        agent
            .dispatch
            .pending_prompts
            .retain(|prompt| !matches!(prompt.source, PendingPromptSource::FinalChallenge { .. }));
        agent.turn.challenge_branch = None;
        self.set_agent_turn_state(cid, AgentTurnState::Idle);
    }

    /// Project one committed display name into the exact current runtime for
    /// its stable agent identity.
    pub(super) fn project_committed_agent_display_name(
        &mut self,
        name: &tau_proto::AgentDisplayNameSet,
    ) {
        let Some(cid) = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(&name.agent_id)
            .cloned()
        else {
            return;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            return;
        };
        if agent.identity.agent_id.as_ref() != Some(&name.agent_id)
            || agent.identity.session_id != self.session_runtime.current_session_id
        {
            return;
        }
        if let Some(display_name) = normalize_display_name(Some(&name.display_name)) {
            agent.identity.display_name = Some(display_name);
        }
    }

    /// Fold one committed session-correlated accounting fact at most once.
    pub(super) fn fold_committed_standalone_accounting(
        &mut self,
        accounted: &tau_proto::ProviderStandaloneExecutionAccounted,
        source: Option<&tau_proto::ConnectionId>,
        publish_stats: bool,
    ) {
        if accounted.session_id != self.session_runtime.current_session_id {
            return;
        }
        let key = (accounted.agent_prompt_id.clone(), accounted.logical_attempt);
        if self
            .prompt_coordination
            .standalone_accounting
            .folded
            .contains_key(&key)
        {
            return;
        }
        let phase = if accounted.finality
            == tau_proto::StandaloneExecutionAccountingFinality::AwaitingCancelledTerminal
        {
            FoldedStandaloneAccountingPhase::AwaitingCorrection
        } else {
            FoldedStandaloneAccountingPhase::Final
        };
        self.prompt_coordination
            .standalone_accounting
            .folded
            .insert(key.clone(), phase);
        self.session_runtime
            .current_session_state
            .token_usage
            .start_request(&accounted.model);
        self.fold_standalone_accounting_payload(
            &accounted.agent_id,
            &accounted.model,
            &accounted.usage,
            accounted.estimated_api_cost_increment,
            source,
            publish_stats,
        );
        if phase == FoldedStandaloneAccountingPhase::AwaitingCorrection
            && let Some(pending) = self
                .prompt_coordination
                .standalone_accounting
                .pending_corrections
                .remove(&key)
        {
            self.publish_standalone_execution_accounting_correction_event(
                &pending.cid,
                pending.corrected,
            );
        } else if phase == FoldedStandaloneAccountingPhase::Final {
            self.finish_agent_removal_after_standalone_accounting(&accounted.agent_id);
        }
    }

    /// Fold the sole correction without counting a second backend request.
    pub(super) fn fold_committed_standalone_accounting_correction(
        &mut self,
        corrected: &tau_proto::ProviderStandaloneExecutionAccountingCorrected,
        source: Option<&tau_proto::ConnectionId>,
        publish_stats: bool,
    ) {
        if corrected.session_id != self.session_runtime.current_session_id {
            return;
        }
        let key = (corrected.agent_prompt_id.clone(), corrected.logical_attempt);
        if self
            .prompt_coordination
            .standalone_accounting
            .folded
            .get(&key)
            != Some(&FoldedStandaloneAccountingPhase::AwaitingCorrection)
        {
            return;
        }
        self.prompt_coordination
            .standalone_accounting
            .folded
            .insert(key, FoldedStandaloneAccountingPhase::Corrected);
        self.fold_standalone_accounting_payload(
            &corrected.agent_id,
            &corrected.model,
            &corrected.usage,
            corrected.estimated_api_cost_increment,
            source,
            publish_stats,
        );
        self.finish_agent_removal_after_standalone_accounting(&corrected.agent_id);
    }

    /// Continue an unload only after its final accounting publication commits.
    fn finish_agent_removal_after_standalone_accounting(&mut self, agent_id: &tau_proto::AgentId) {
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(agent_id.as_str())) else {
            return;
        };
        if self
            .prompt_coordination
            .standalone_accounting
            .pending_agent_removals
            .contains(&cid)
            && !self.has_unsettled_standalone_accounting_for(&cid)
        {
            self.prompt_coordination
                .standalone_accounting
                .pending_agent_removals
                .remove(&cid);
            self.remove_agent(&cid);
        }
    }

    /// Apply known token and cost payload without changing request count.
    fn fold_standalone_accounting_payload(
        &mut self,
        agent_id: &tau_proto::AgentId,
        model: &tau_proto::ModelId,
        usage: &tau_proto::StandaloneExecutionUsage,
        increment: Option<tau_proto::EstimatedApiCost>,
        source: Option<&tau_proto::ConnectionId>,
        publish_stats: bool,
    ) {
        if let tau_proto::StandaloneExecutionUsage::Known(usage) = usage {
            self.session_runtime
                .current_session_state
                .token_usage
                .add_sent(model, usage.prompt_sent_tokens, usage.prompt_cached_tokens);
            self.session_runtime
                .current_session_state
                .token_usage
                .add_received(model, usage.response_received_tokens);
        }
        let Some(increment) = increment else {
            if publish_stats
                && let Some(cid) = self.runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
            {
                self.emit_agent_stats_updated_from(&cid, source);
            }
            return;
        };
        if publish_stats {
            self.add_estimated_cost_increment(agent_id, increment, source);
        } else {
            let pending = self
                .prompt_coordination
                .standalone_accounting
                .pending_costs
                .entry(agent_id.clone())
                .or_default();
            *pending = tau_proto::EstimatedApiCost::from_picodollars(
                pending
                    .as_picodollars()
                    .saturating_add(increment.as_picodollars()),
            );
        }
    }

    /// Synchronize idle continuation budget state after selected ancestry
    /// moves.
    ///
    /// Planned, owner-pending, and active lineage states retain their exact
    /// publication or terminal authority and are reconciled by their dedicated
    /// repair paths instead.
    pub(super) fn reproject_idle_output_length_budget(&mut self, cid: &AgentId) {
        let Some(agent_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.clone())
        else {
            return;
        };
        let projected = self
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .and_then(tau_core::AgentTree::output_length_budget_spent_outer_turn);
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        if !matches!(
            agent.turn.output_length_continuation,
            path_crate_agent::OutputLengthContinuationState::None
                | path_crate_agent::OutputLengthContinuationState::Spent { .. }
        ) {
            return;
        }
        agent.turn.output_length_continuation = projected.map_or(
            path_crate_agent::OutputLengthContinuationState::None,
            |outer_turn_id| path_crate_agent::OutputLengthContinuationState::Spent {
                outer_turn_id,
            },
        );
    }

    pub(super) fn finish_manual_compaction_tool_with_error(
        &mut self,
        call_id: ToolCallId,
        tool_name: ToolName,
        message: &str,
        passive: bool,
    ) {
        if passive
            && self
                .tool_routing
                .tool_runtime
                .tool_turn
                .background_selected(&call_id)
        {
            self.handle_background_tool_error_inner(
                Some(crate::harness::harness_connection_id()),
                ToolError {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id,
                    tool_name,
                    tool_type: tau_proto::ToolType::Function,
                    message: message.to_owned(),
                    details: None,
                    display: None,
                    originator: PromptOriginator::User,
                },
                BackgroundCompletionPromptMode::QueuePassive,
                tau_proto::ToolTerminalCause::ToolError,
            );
        } else {
            self.finish_prebuilt_internal_tool_error(ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id,
                tool_name,
                tool_type: tau_proto::ToolType::Function,
                message: message.to_owned(),
                details: None,
                display: None,
                originator: PromptOriginator::User,
            });
        }
    }

    /// Merges a captured activation cut with the earliest selected message
    /// wake.
    ///
    /// Comparable selected-branch cuts choose the ancestor so every owed
    /// activation remains in the exact suffix. A cut outside the selected
    /// branch, or two incomparable cuts, returns `None`; branch-owned callers
    /// must keep that activation dormant rather than scalarizing it to root.
    pub(crate) fn earliest_activation_cut(
        &self,
        cid: &AgentId,
        captured: Option<tau_proto::AgentHead>,
    ) -> Option<tau_proto::AgentHead> {
        self.selected_branch_wake_view(cid)?
            .earliest_activation_cut(captured)
    }

    /// Select one exact inference checkpoint for both ordinary and intercepted
    /// dispatch paths without claiming its runtime state.
    pub(crate) fn select_inference_dispatch(
        &self,
        cid: &AgentId,
        captured_activation_cut: Option<tau_proto::AgentHead>,
    ) -> Result<InferenceDispatchSelection, InferenceDispatchSelectionError> {
        let selected_wakes = self.selected_branch_wake_view(cid);
        self.select_inference_dispatch_with_wake_view(
            cid,
            captured_activation_cut,
            selected_wakes.as_ref(),
        )
    }

    /// The model already owed a dispatch, in checkpoint selection order.
    /// Preflight and compaction pauses must respect this same authority
    /// before the successor claims its checkpoint.
    pub(super) fn captured_inference_model<'a>(
        &'a self,
        cid: &AgentId,
        agent: &'a Agent,
    ) -> Option<&'a tau_proto::ModelId> {
        if let Some(retry) = self.prompt_coordination.provider_admission.retries.get(cid)
            && let Some(checkpoint) = &retry.checkpoint
        {
            return Some(&checkpoint.model);
        }
        if let path_crate_agent::OutputLengthContinuationState::OwnerReady(continuation) =
            &agent.turn.output_length_continuation
        {
            return Some(&continuation.plan.dispatch.model);
        }
        let tree = self
            .session_runtime
            .agent_store
            .agent(agent.identity.agent_id.as_deref()?)?;
        tree.pending_interrupted_inference()
            .or_else(|| tree.pending_inference_continuation())
            .map(|source| &source.model)
    }

    /// Selects inference authority using one existing selected-wake projection.
    pub(crate) fn select_inference_dispatch_with_wake_view(
        &self,
        cid: &AgentId,
        captured_activation_cut: Option<tau_proto::AgentHead>,
        selected_wakes: Option<&super::selected_branch_wake_view::SelectedBranchWakeView>,
    ) -> Result<InferenceDispatchSelection, InferenceDispatchSelectionError> {
        if let Some(retry) = self.prompt_coordination.provider_admission.retries.get(cid)
            && let Some(checkpoint) = retry.checkpoint.as_ref()
        {
            if !self.inference_retry_selected(&retry.failed) {
                return Err(InferenceDispatchSelectionError::OutputLengthBranchInvalid);
            }
            return Ok(InferenceDispatchSelection {
                model: checkpoint.model.clone(),
                operation: checkpoint.operation,
                activation_cut: checkpoint.activation_cut,
            });
        }
        let agent = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .ok_or(InferenceDispatchSelectionError::MissingModel)?;
        let output_length = match &agent.turn.output_length_continuation {
            path_crate_agent::OutputLengthContinuationState::OwnerReady(dispatch) => {
                let selected = agent
                    .identity
                    .head
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                if dispatch.through != selected {
                    return Err(InferenceDispatchSelectionError::OutputLengthBranchInvalid);
                }
                Some(dispatch.clone())
            }
            _ => None,
        };
        let model = self
            .captured_inference_model(cid, agent)
            .cloned()
            .or_else(|| self.model_for_agent_role(agent))
            .ok_or(InferenceDispatchSelectionError::MissingModel)?;
        let operation = output_length
            .as_ref()
            .map_or(tau_proto::PromptOperation::Inference, |continuation| {
                continuation.plan.dispatch.operation
            });
        let activation_cut = output_length
            .as_ref()
            .map(|continuation| continuation.plan.dispatch.activation_cut)
            .or_else(|| {
                let captured = captured_activation_cut
                    .or_else(|| self.activation_cut_before_current_head(cid))
                    .or(Some(tau_proto::AgentHead::Root));
                selected_wakes.map_or_else(
                    || self.earliest_activation_cut(cid, captured),
                    |view| view.earliest_activation_cut(captured),
                )
            })
            .ok_or(InferenceDispatchSelectionError::MissingActivationCut)?;
        Ok(InferenceDispatchSelection {
            model,
            operation,
            activation_cut,
        })
    }

    /// Claims one selected inference and installs its write-pending checkpoint
    /// state for either direct or interception-delayed dispatch.
    pub(super) fn claim_inference_checkpoint(
        &mut self,
        cid: &AgentId,
        selection: InferenceDispatchSelection,
    ) -> Option<InferenceCheckpointInput> {
        if self
            .inference_compaction_failure(cid, Some(&selection.model))
            .is_some()
        {
            return None;
        }
        let startup_owned = self
            .agent_runtime
            .agent_registry
            .start_coordinator
            .agents
            .get(cid)
            .and_then(|start_id| {
                self.agent_runtime
                    .agent_registry
                    .start_coordinator
                    .operations
                    .get(start_id)
            })
            .is_some_and(|operation| operation.phase == StartPhase::AwaitDispatchCommit);
        if startup_owned {
            let provider_route = self.provider_runtime.model_routes.get(&selection.model)?;
            self.runtime_io.bus.connection(provider_route)?;
        }
        let prepared_prompt_id = self.claim_prepared_prompt_id(cid);
        let retry = self
            .prompt_coordination
            .provider_admission
            .retries
            .remove(cid);
        if let Some(retry) = retry.as_ref() {
            self.prompt_coordination
                .provider_admission
                .deadlines
                .remove(&(retry.due, cid.clone()));
        }
        let agent = self.agent_runtime.agent_registry.agents.get_mut(cid)?;
        let durable_agent_id = agent.identity.agent_id.clone()?;
        let (agent_prompt_id, through, output_length_continuation) = if let Some(retry) = &retry {
            let through = agent
                .identity
                .head
                .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
            (
                retry.failed.retry.successor_agent_prompt_id.clone(),
                through,
                retry
                    .checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.output_length_continuation.clone()),
            )
        } else if let Some(continuation) = agent.turn.output_length_continuation.claim_pending() {
            (
                continuation.plan.agent_prompt_id,
                continuation.through,
                Some(continuation.plan.owner),
            )
        } else if let Some(prompt_id) = prepared_prompt_id {
            let through = agent
                .identity
                .head
                .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
            (prompt_id, through, None)
        } else {
            let agent_prompt_id = tau_proto::AgentPromptId::parse(format!(
                "ap-{durable_agent_id}-{}",
                agent.dispatch.next_prompt_index
            ))
            .expect("known-safe AgentPromptId must be valid");
            agent.dispatch.next_prompt_index = agent.dispatch.next_prompt_index.saturating_add(1);
            let through = agent
                .identity
                .head
                .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
            (agent_prompt_id, through, None)
        };
        let tree = self
            .session_runtime
            .agent_store
            .agent(durable_agent_id.as_str());
        let triggers = &mut agent.dispatch.prompt_triggers;
        // Classify lineage before the checkpoint fold consumes its source.
        let inherited = tree.map_or(Some(false), |tree| {
            let source = retry
                .as_ref()
                .map(|retry| &retry.failed.agent_prompt_id)
                .or_else(|| {
                    output_length_continuation
                        .as_ref()
                        .map(|owner| &owner.source_agent_prompt_id)
                })
                .or_else(|| {
                    tree.pending_interrupted_inference()
                        .map(|source| &source.agent_prompt_id)
                })
                .or_else(|| {
                    tree.pending_inference_continuation()
                        .map(|source| &source.agent_prompt_id)
                });
            let predecessor = source.map(|id| Some(id) == triggers.fresh_prompt.as_ref());
            let active_turn = triggers.turn_lineage(tree, agent.turn.outer_turn.owned_id());
            predecessor
                .into_iter()
                .chain(active_turn)
                .reduce(|a, b| a && b)
        });
        triggers.claim = Some((agent_prompt_id.clone(), inherited));
        if let Some(inline) = &mut agent.dispatch.inline_compaction {
            if inline.model == selection.model
                && inline
                    .attempt
                    .as_ref()
                    .is_none_or(|id| id == &agent_prompt_id)
            {
                inline.attempt = Some(agent_prompt_id.clone());
            } else {
                agent.dispatch.inline_compaction = None;
            }
        }
        agent.dispatch.activation_dispatch =
            path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
                retry: retry.map(Box::new),
                owner: path_crate_agent::InferenceCheckpointOwner::Inference,
                agent_prompt_id: agent_prompt_id.clone(),
                through,
                dispatch: crate::agent::InferenceDispatchOwnership {
                    model: selection.model.clone(),
                    operation: selection.operation,
                    activation_cut: selection.activation_cut,
                },
            };
        Some(InferenceCheckpointInput {
            durable_agent_id,
            agent_prompt_id,
            through,
            selection,
            output_length_continuation,
        })
    }

    /// Writes or retains `event` in its semantic store and folds it into the
    /// corresponding in-memory view. Session membership facts go to the session
    /// store; agent transcript facts go to the owning agent store. Either store
    /// may choose a durable or memory-only path based on session/agent
    /// persistence. Returns the owning journal sequence and last folded
    /// transcript node, when applicable. A context input accepted under an
    /// open tool-calling assistant may commit with no node until the round
    /// terminalizes.
    pub(super) fn persist_semantic_event(
        &mut self,
        source: Option<tau_core::PersistedEventSource>,
        event: &Event,
        persist: bool,
        parent: tau_core::AgentEventParent,
        sync_head_for: Option<&ConversationHeadSync>,
        recorded_at: tau_proto::UnixMicros,
    ) -> Result<Option<tau_core::AgentAppendOutcome>, HarnessError> {
        if let Event::AgentStarted(started) = event
            && self
                .agent_runtime
                .agent_registry
                .precommitted_starts
                .remove(started.agent_id.as_str())
        {
            return Ok(None);
        }
        if let Some(call_id) = match event {
            Event::ProviderToolResult(result) => Some(&result.call_id),
            Event::ProviderToolError(error) => Some(&error.call_id),
            _ => None,
        } && !persist
            && self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(call_id)
                .or_else(|| {
                    self.tool_routing
                        .tool_runtime
                        .peer_internal_tool_agents
                        .get(call_id)
                })
                .is_none_or(|cid| !self.tool_terminal_has_open_durable_owner(cid, call_id))
        {
            // Harness-owned wait and peer completions can have a live agent
            // route without a declared transcript call. They still
            // publish the authoritative provider-shaped fact before
            // projections, but have no semantic journal owner to
            // accept it.
            return Ok(None);
        }
        if !semantic_event_router::should_persist_event(event, persist) {
            return Ok(None);
        }
        if matches!(event, Event::ToolRequest(_) | Event::ToolStarted(_)) {
            if !self.session_restore_event_targets_loaded_agent(event) {
                return Err(HarnessError::Participant(format!(
                    "session restore event {} targets an agent that is not loaded in session {}",
                    event.name(),
                    self.session_runtime.current_session_id
                )));
            }
            self.session_runtime.store.append_session_restore_event_at(
                self.session_runtime.current_session_id.as_str(),
                source,
                event.clone(),
                recorded_at,
            )?;
            return Ok(None);
        }
        if let Event::SessionPeerLaneChanged(change) = event {
            self.session_runtime.store.append_session_event_at(
                change.lane().session.as_str(),
                source,
                event.clone(),
                recorded_at,
            )?;
            return Ok(None);
        }
        if let Event::SessionPeerConsentChanged(change) = event {
            self.session_runtime.store.append_session_event_at(
                change.offer.owner.session.as_str(),
                source,
                event.clone(),
                recorded_at,
            )?;
            return Ok(None);
        }
        if let Event::SessionChannelRouteChanged(change) = event {
            self.session_runtime.store.append_session_event_at(
                change.session_id.as_str(),
                source,
                event.clone(),
                recorded_at,
            )?;
            return Ok(None);
        }
        if let Some(session_id) = semantic_event_router::session_membership_id_for_event(event) {
            let event_persistence = self.session_membership_event_persistence(event);
            self.session_runtime
                .store
                .append_session_event_at_with_persistence(
                    session_id.as_str(),
                    source,
                    event.clone(),
                    recorded_at,
                    event_persistence,
                )?;
            return Ok(None);
        }
        let Some(agent_id) = self
            .agent_id_for_event(event)
            .or_else(|| self.agent_scoped_agent_id_for_event(event, sync_head_for))
        else {
            return Ok(None);
        };
        if matches!(event, Event::AgentMessageSent(_))
            && (self.historical_sender_without_membership(&agent_id)
                || !self
                    .session_runtime
                    .agent_store
                    .has_managed_persistence_lease(&agent_id))
        {
            self.session_runtime
                .store
                .append_session_event_at_with_persistence(
                    self.session_runtime.current_session_id.as_str(),
                    source,
                    event.clone(),
                    recorded_at,
                    self.session_runtime.storage_mode.session_persistence(),
                )?;
            return Ok(None);
        }
        if matches!(event, Event::AgentStarted(_))
            && self
                .session_runtime
                .agent_store
                .agent_persistence(agent_id.as_str())
                .is_durable()
            && !self
                .session_runtime
                .agent_store
                .agent_id_is_reserved(agent_id.as_str())
        {
            self.session_runtime
                .agent_store
                .reserve_new_agent(agent_id.as_str())?;
        }
        let outcome = if matches!(event, Event::ProviderResponseFinished(_))
            && let Some(observation_id) = sync_head_for
                .and_then(ConversationHeadSync::completion)
                .and_then(AgentPublishCompletion::frozen_tool_calls)
                .and_then(|calls| calls.calls.first()?.call.call_ref)
                .map(|call_ref| call_ref.declaration)
        {
            self.session_runtime
                .agent_store
                .append_agent_event_at_with_observation_id(
                    agent_id.as_str(),
                    source,
                    parent,
                    event.clone(),
                    recorded_at,
                    observation_id,
                )?
        } else if let Some(call_id) = canonical_tool_terminal_call_id(event)
            && let Some(observation_id) = self
                .tool_routing
                .tool_runtime
                .pending_terminal_observations
                .get(call_id)
                .map(|terminal| terminal.observation_id)
        {
            let outcome = self
                .session_runtime
                .agent_store
                .append_agent_event_at_with_observation_id(
                    agent_id.as_str(),
                    source,
                    parent,
                    event.clone(),
                    recorded_at,
                    observation_id,
                )?;
            self.tool_routing
                .tool_runtime
                .pending_terminal_observations
                .remove(call_id);
            outcome
        } else {
            self.session_runtime.agent_store.append_agent_event_at(
                agent_id.as_str(),
                source,
                parent,
                event.clone(),
                recorded_at,
            )?
        };
        self.check_history_pin_budget();
        Ok(Some(outcome))
    }

    pub(super) fn session_restore_event_targets_loaded_agent(&self, event: &Event) -> bool {
        let agent_id = match event {
            Event::ToolRequest(request) => &request.agent_id,
            Event::ToolStarted(started) => &started.agent_id,
            _ => return true,
        };
        self.session_runtime
            .store
            .session(self.session_runtime.current_session_id.as_str())
            .is_some_and(|session| session.contains_agent(agent_id))
            || self
                .agent_runtime
                .agent_registry
                .agent_routes
                .keys()
                .any(|loaded_agent_id| loaded_agent_id == agent_id)
    }

    pub(super) fn session_membership_event_persistence(
        &self,
        event: &Event,
    ) -> tau_core::SessionPersistenceMode {
        let agent_id = match event {
            Event::SessionAgentLoaded(loaded) => &loaded.agent_id,
            Event::SessionAgentUnloaded(unloaded) => &unloaded.agent_id,
            _ => return tau_core::SessionPersistenceMode::Durable,
        };
        if self.agent_is_ephemeral(agent_id) {
            tau_core::SessionPersistenceMode::Ephemeral
        } else {
            tau_core::SessionPersistenceMode::Durable
        }
    }

    pub(super) fn agent_is_ephemeral(&self, agent_id: &tau_proto::AgentId) -> bool {
        if self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(agent_id.as_str())
            .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
            .is_some_and(|agent| agent.identity.persistence.is_ephemeral())
        {
            return true;
        }
        self.session_runtime
            .agent_store
            .agent_persistence(agent_id.as_str())
            .is_ephemeral()
    }

    pub(super) fn agent_scoped_agent_id_for_event(
        &self,
        event: &Event,
        sync_head_for: Option<&ConversationHeadSync>,
    ) -> Option<tau_proto::AgentId> {
        if !matches!(
            event,
            Event::ProviderToolResult(_)
                | Event::ToolOutputUpdated(_)
                | Event::ProviderToolError(_)
                | Event::ToolResult(_)
                | Event::ToolResultDisplay(_)
                | Event::ToolError(_)
                | Event::ToolCancelled(_)
                | Event::ToolBackgroundResult(_)
                | Event::ToolBackgroundResultDisplay(_)
                | Event::ToolBackgroundError(_)
        ) {
            return None;
        }
        let sync = sync_head_for?;
        sync.agent_id.clone().or_else(|| {
            self.agent_runtime
                .agent_registry
                .agents
                .get(&sync.cid)?
                .identity
                .agent_id
                .clone()
        })
    }

    pub(super) fn suppress_event_debug(
        &self,
        event: &Event,
        sync_head_for: Option<&ConversationHeadSync>,
    ) -> bool {
        matches!(event, Event::ExtensionEvent(custom)
            if custom.agent_id().is_some_and(|agent| self.agent_is_ephemeral(agent)))
            || self.agent_creation_event_targets_ephemeral_agent(event)
            || self.message_fact_targets_ephemeral_agent(event)
            || self.provider_event_targets_ephemeral_agent(event)
            || self.agent_addressed_event_targets_ephemeral_agent(event)
            || self.agent_operational_event_targets_ephemeral_agent(event)
            || self.suppress_tool_event_debug(event)
            || self.agent_scoped_event_targets_ephemeral_agent(event, sync_head_for)
    }

    pub(super) fn provider_event_targets_ephemeral_agent(&self, event: &Event) -> bool {
        let prompt_id = match event {
            Event::ProviderPromptSubmittedReported(value)
            | Event::ProviderPromptSubmitted(value) => Some(&value.agent_prompt_id),
            Event::ProviderResponseUpdatedReported(value)
            | Event::ProviderResponseUpdated(value) => Some(&value.agent_prompt_id),
            Event::ProviderResponseFinishedReported(value) => Some(&value.agent_prompt_id),
            Event::ProviderResponseFinished(value) => Some(&value.agent_prompt_id),
            Event::ProviderCacheMissDiagnosticReported(value)
            | Event::ProviderCacheMissDiagnostic(value) => Some(&value.agent_prompt_id),
            Event::ProviderRetryPromptResultReported(value) => {
                return self
                    .ui_runtime
                    .pending_retry_prompts
                    .get(&value.request_id)
                    .is_some_and(|pending| self.agent_is_ephemeral(&pending.target_agent_id))
                    || self
                        .prompt_coordination
                        .prompt_runtime
                        .ephemeral_provider_retry_requests
                        .contains(&value.request_id);
            }
            _ => None,
        };
        prompt_id.is_some_and(|prompt_id| self.provider_prompt_targets_ephemeral(prompt_id))
    }

    pub(super) fn provider_prompt_targets_ephemeral(&self, prompt_id: &AgentPromptId) -> bool {
        self.prompt_coordination
            .prompt_runtime
            .ephemeral_provider_prompts
            .contains(prompt_id)
            || self
                .prompt_coordination
                .prompt_runtime
                .agents
                .get(prompt_id)
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
                .is_some_and(|agent| agent.identity.persistence.is_ephemeral())
    }

    /// Return whether a message fact selects an ephemeral agent journal.
    pub(super) fn message_fact_targets_ephemeral_agent(&self, event: &Event) -> bool {
        event
            .message_agent_target()
            .and_then(|target| tau_proto::AgentId::parse(target.as_str()).ok())
            .is_some_and(|agent_id| self.agent_is_ephemeral(&agent_id))
    }

    pub(super) fn agent_operational_event_targets_ephemeral_agent(&self, event: &Event) -> bool {
        match event {
            Event::AgentStatsUpdated(stats) => self.agent_is_ephemeral(&stats.agent_id),
            Event::AgentWatchesUpdated(watches) => {
                self.agent_is_ephemeral(&watches.watcher_id)
                    || watches
                        .watched_agent_ids
                        .iter()
                        .any(|agent_id| self.agent_is_ephemeral(agent_id))
                    || watches
                        .changed_agent_id
                        .as_ref()
                        .is_some_and(|agent_id| self.agent_is_ephemeral(agent_id))
            }
            _ => false,
        }
    }

    pub(super) fn agent_creation_event_targets_ephemeral_agent(&self, event: &Event) -> bool {
        match event {
            Event::UiCreateAgent(req) => {
                req.ephemeral || self.agent_id_is_ephemeral(&req.parent_agent)
            }
            Event::StartAgentRequest(request) => {
                self.agent_id_is_ephemeral(&request.parent_agent)
                    || request
                        .tool_call_id
                        .as_ref()
                        .is_some_and(|call_id| self.tool_call_targets_ephemeral_agent(call_id))
            }
            _ => false,
        }
    }

    pub(super) fn agent_addressed_event_targets_ephemeral_agent(&self, event: &Event) -> bool {
        Self::agent_addressed_event_agent_id(event)
            .is_some_and(|agent_id| self.agent_is_ephemeral(agent_id))
    }

    pub(super) fn agent_addressed_event_agent_id(event: &Event) -> Option<&tau_proto::AgentId> {
        match event {
            Event::UiPromptSubmitted(prompt) => Some(&prompt.agent_id),
            Event::AgentPromptCreated(prompt) => Some(&prompt.agent_id),
            Event::AgentPromptStarted(prompt) => Some(&prompt.agent_id),
            Event::AgentCompactionArchiveReady(ready) => Some(&ready.agent_id),
            Event::ProviderAttemptFailed(failed) => Some(&failed.agent_id),
            Event::AgentPromptQueued(prompt) => Some(&prompt.agent_id),
            Event::AgentPromptRecalled(prompt) => Some(&prompt.agent_id),
            Event::AgentPromptRejected(prompt) => Some(&prompt.agent_id),
            Event::AgentPromptTerminated(prompt) => Some(&prompt.agent_id),
            Event::AgentPromptFailed(prompt) => Some(&prompt.agent_id),
            Event::AgentPromptPrewarmRequested(prompt) => Some(&prompt.agent_id),
            Event::ExtInternalPromptSubmitRequest(request) => Some(&request.agent_id),
            Event::ToolRequest(request) => Some(&request.agent_id),
            Event::ToolStarted(started) => Some(&started.agent_id),
            _ => None,
        }
    }

    /// Keep child output live-only even for durable agents. Requests and
    /// starts retain ordinary agent-scoped logging.
    fn suppress_tool_event_debug(&self, event: &Event) -> bool {
        let call_id = match event {
            Event::ToolOutputReported(output) => &output.call_id,
            Event::ToolOutputUpdated(update) => &update.output.call_id,
            Event::ToolRejected(rejected) => &rejected.call_id,
            Event::ToolResult(result)
            | Event::ProviderToolResult(result)
            | Event::ToolResultReported(result) => &result.call_id,
            Event::ToolResultDisplay(display) => &display.call_id,
            Event::ToolError(error)
            | Event::ProviderToolError(error)
            | Event::ToolErrorReported(error) => &error.call_id,
            Event::ToolBackgroundResult(result) => &result.call_id,
            Event::ToolBackgroundResultDisplay(display) => &display.call_id,
            Event::ToolBackgroundError(error) => &error.call_id,
            Event::ToolProgress(progress) | Event::ToolProgressReported(progress) => {
                &progress.call_id
            }
            Event::ToolCancelRequest(cancel) => &cancel.target_call_id,
            Event::ToolCancellationScheduled(schedule) => &schedule.target_call_id,
            Event::ToolCancelled(cancelled) | Event::ToolCancelledReported(cancelled) => {
                &cancelled.call_id
            }
            _ => return false,
        };
        self.tool_routing
            .tool_runtime
            .tombstones
            .exec_debug_exclusions
            .contains(call_id)
            || self.tool_call_targets_ephemeral_agent(call_id)
    }

    pub(super) fn agent_scoped_event_targets_ephemeral_agent(
        &self,
        event: &Event,
        sync_head_for: Option<&ConversationHeadSync>,
    ) -> bool {
        self.agent_id_for_event(event)
            .or_else(|| self.agent_scoped_agent_id_for_event(event, sync_head_for))
            .is_some_and(|agent_id| self.agent_is_ephemeral(&agent_id))
    }

    pub(super) fn agent_id_is_ephemeral(&self, agent_id: &Option<tau_proto::AgentId>) -> bool {
        agent_id
            .as_ref()
            .is_some_and(|agent_id| self.agent_is_ephemeral(agent_id))
    }

    pub(super) fn tool_call_targets_ephemeral_agent(
        &self,
        call_id: &tau_proto::ToolCallId,
    ) -> bool {
        self.tool_routing
            .tool_runtime
            .tombstones
            .completed_ephemeral_calls
            .contains(call_id)
            || self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(call_id)
                .or_else(|| {
                    self.tool_routing
                        .tool_runtime
                        .peer_internal_tool_agents
                        .get(call_id)
                })
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
                .is_some_and(|agent| agent.identity.persistence.is_ephemeral())
    }

    pub(super) fn agent_id_for_event(&self, event: &Event) -> Option<tau_proto::AgentId> {
        match event {
            Event::AgentStarted(started) => Some(started.agent_id.clone()),
            Event::AgentUserInteractionRecorded(interaction) => Some(interaction.agent_id.clone()),
            Event::AgentDisplayNameSet(name) => Some(name.agent_id.clone()),
            Event::AgentInitializationContextSet(context) => Some(context.agent_id.clone()),
            Event::AgentTimerPresetsApplied(applied) => Some(applied.agent_id.clone()),
            Event::AgentMetadataSet(set) => Some(set.agent_id.clone()),
            Event::AgentMetadataUnset(unset) => Some(unset.agent_id.clone()),
            Event::AgentMetadataSetRequest(set) => Some(set.agent_id.clone()),
            Event::AgentMetadataUnsetRequest(unset) => Some(unset.agent_id.clone()),
            Event::AgentPromptSubmitted(prompt) => Some(prompt.agent_id.clone()),
            Event::AgentPromptSteered(prompt) => Some(prompt.agent_id.clone()),
            Event::AgentPromptStarted(prompt) => Some(prompt.agent_id.clone()),
            Event::ProviderAttemptFailed(failed) => Some(failed.agent_id.clone()),
            Event::AgentOuterTurnStarted(turn) => Some(turn.agent_id.clone()),
            Event::AgentExecFinal(answer) => Some(answer.agent_id.clone()),
            Event::AgentOuterTurnFinished(turn) => Some(turn.agent_id.clone()),
            Event::AgentPromptCreated(prompt) => Some(prompt.agent_id.clone()),
            Event::AgentPromptTerminated(prompt) => Some(prompt.agent_id.clone()),
            Event::AgentCompactionTriggered(triggered) => Some(triggered.agent_id.clone()),
            Event::AgentCompacted(compacted) => Some(compacted.agent_id.clone()),
            Event::AgentCompactionArchiveReady(ready) => Some(ready.agent_id.clone()),
            Event::AgentStandaloneCompactionStarted(started) => Some(started.agent_id.clone()),
            Event::AgentManualCompactionRequested(requested) => {
                Some(requested.target_agent_id.clone())
            }
            Event::AgentManualCompactionRequestFailed(failed) => {
                Some(failed.target_agent_id.clone())
            }
            Event::AgentManualCompactionRequestSatisfied(satisfied) => {
                Some(satisfied.target_agent_id.clone())
            }
            Event::AgentStandaloneCompactionFailed(failed) => Some(failed.agent_id.clone()),
            Event::AgentInferenceDispatchStarted(started) => Some(started.agent_id.clone()),
            Event::AgentUserMessageInjected(injected) => Some(injected.agent_id.clone()),
            Event::AgentPassiveContextAppended(appended) => Some(appended.agent_id.clone()),
            Event::ExtPassiveContextAppendRequest(request) => Some(request.agent_id.clone()),
            Event::ExtPassiveContextAppendResult(result) => Some(result.agent_id.clone()),
            Event::AgentMessageSent(message) => Some(message.sender_id.clone()),
            Event::AgentMessageReceived(message) => Some(message.recipient_id.clone()),
            Event::PeerMessageReviewUpdated(update) => Some(update.source.main_agent_id.clone()),
            Event::AgentHeadMoved(moved) => Some(moved.agent_id.clone()),
            Event::ProviderResponseFinished(finished) => Some(finished.agent_id.clone()),
            Event::ProviderStandaloneExecutionAccounted(accounted) => {
                Some(accounted.agent_id.clone())
            }
            Event::ProviderStandaloneExecutionAccountingCorrected(corrected) => {
                Some(corrected.agent_id.clone())
            }
            Event::ProviderToolResult(result) => self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(&result.call_id)
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
                .and_then(|conv| conv.identity.agent_id.clone()),
            Event::ToolOutputUpdated(update) => self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(&update.output.call_id)
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
                .and_then(|conv| conv.identity.agent_id.clone()),
            Event::ProviderToolError(error) | Event::ToolError(error) => self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(&error.call_id)
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
                .and_then(|conv| conv.identity.agent_id.clone()),
            Event::ToolBackgroundResult(result) => self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(&result.call_id)
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
                .and_then(|conv| conv.identity.agent_id.clone()),
            Event::ToolBackgroundError(error) => self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(&error.call_id)
                .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
                .and_then(|conv| conv.identity.agent_id.clone()),
            _ => None,
        }
    }
}
