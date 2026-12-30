//! Content-free provider admission before ordinary checkpoint selection.

use super::*;
mod cooldown;

pub(super) use cooldown::PreparedProviderProbe;

/// Convert cumulative episode failures to the next finite transport ordinal.
pub(super) fn attempt_after_failures(failures: u64) -> tau_proto::ProviderAttempt {
    tau_proto::ProviderAttempt::new(u32::try_from(failures.saturating_add(1)).unwrap_or(u32::MAX))
        .expect("retry attempt is nonzero")
}

/// Process-local preparation ownership; durable retry obligations live in
/// trees.
#[derive(Default)]
pub(super) struct ProviderAttemptAdmissionState {
    /// One admission owner per loaded agent, never containing prompt context.
    pub(super) pending: HashMap<AgentId, PendingProviderAttempt>,
    /// Fresh single-use correlations within this harness process.
    next_id: u64,
    /// Committed, content-free retry debt indexed by loaded owner.
    pub(super) retries: HashMap<AgentId, provider_retry_work::ProviderRetryWork>,
    /// Ordered wake index; removing a wake does not discard its durable debt.
    pub(super) deadlines: BTreeSet<(Instant, AgentId)>,
    /// Shared evidence keyed only by connection and allocated profile epoch.
    cooldowns: cooldown::ProviderCooldowns,
}

/// One credential/capacity handshake bound to an exact live provider and agent.
pub(super) struct PendingProviderAttempt {
    /// Provider connection that owns credentials and finite execution capacity.
    pub(super) source: tau_proto::ConnectionId,
    /// Runtime incarnation prevents a reloaded agent inheriting an old grant.
    runtime_incarnation: u64,
    /// Session generation prevents admission crossing teardown.
    session_generation: session_runtime_state::SessionGeneration,
    /// Content-free request whose prompt identity is reserved before
    /// checkpoint.
    pub(super) request: tau_proto::ProviderAttemptPreparation,
    /// Credential-resolved profile epoch, never an account hash.
    pub(super) profile_epoch: Option<u64>,
    /// Whether one bounded execution slot has been reserved.
    ready: bool,
    /// Whether materialization has claimed this grant.
    claimed: bool,
    /// Original activation boundary, independent of eventual selected head.
    activation_cut: Option<tau_proto::AgentHead>,
    /// Shared-evidence generation captured by an explicit credential-ready
    /// probe.
    probe_generation: Option<u64>,
    /// Content-free parking deadline; no provider capacity is held while
    /// parked.
    pub(super) parked_until: Option<Instant>,
}

impl PendingProviderAttempt {
    /// A replacement provider can still be preparing a committed checkpoint,
    /// including while its admission waits for a profile cooldown.
    pub(super) fn is_preparing(
        &self,
        prompt: &AgentPromptId,
        incarnation: u64,
        generation: session_runtime_state::SessionGeneration,
    ) -> bool {
        !self.ready
            && &self.request.agent_prompt_id == prompt
            && self.runtime_incarnation == incarnation
            && self.session_generation == generation
    }
}

impl Harness {
    /// Routes observers under the original prompt name, then restores the
    /// directed execution envelope without cloning its prompt payload.
    pub(super) fn publish_provider_prompt_observers(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        frame: HarnessOutputMessage,
        redacted: impl FnOnce() -> HarnessOutputMessage,
    ) -> HarnessOutputMessage {
        let HarnessOutputMessage::Deliver(mut delivery) = frame else {
            return frame;
        };
        let (event, admission_id) = match *delivery.event {
            Event::AgentProviderAttemptExecuteRequested(execute) => (
                Event::AgentPromptCreated(execute.prompt),
                Some(execute.admission_id),
            ),
            event => (event, None),
        };
        delivery.event = Box::new(event);
        let frame = self
            .runtime_io
            .bus
            .publish_event_from_excluding_kinds_lazy_without_report(
                source,
                HarnessOutputMessage::Deliver(delivery),
                &[ClientKind::Provider],
                redacted,
            );
        let Some(admission_id) = admission_id else {
            return frame;
        };
        let HarnessOutputMessage::Deliver(mut delivery) = frame else {
            return frame;
        };
        delivery.event = Box::new(match *delivery.event {
            Event::AgentPromptCreated(prompt) => {
                Event::AgentProviderAttemptExecuteRequested(tau_proto::ProviderAttemptExecute {
                    admission_id,
                    prompt,
                })
            }
            event => event,
        });
        HarnessOutputMessage::Deliver(delivery)
    }

    /// Releases admission state on terminal or pre-delivery disposal. A
    /// consumed provider token is harmless to release and cannot cancel
    /// executed work.
    pub(super) fn release_provider_attempt_tracking(&mut self, prompt: &AgentPromptId) {
        let cid = self
            .prompt_coordination
            .provider_admission
            .pending
            .iter()
            .find(|(_, pending)| &pending.request.agent_prompt_id == prompt)
            .map(|(cid, _)| cid.clone());
        if let Some(cid) = cid {
            self.release_provider_attempt_for_agent(&cid);
        }
    }

    /// Wraps only the directed provider copy; observers retain the prompt
    /// event.
    pub(super) fn provider_attempt_execution_event(
        &self,
        source: &tau_proto::ConnectionId,
        event: &Event,
    ) -> Option<Event> {
        if !self.provider_requires_attempt_admission(source) {
            return Some(event.clone());
        }
        let Event::AgentPromptCreated(prompt) = event else {
            return None;
        };
        let pending = self
            .prompt_coordination
            .provider_admission
            .pending
            .values()
            .find(|pending| {
                pending.source == *source
                    && pending.request.agent_prompt_id == prompt.agent_prompt_id
                    && pending.request.agent_id == prompt.agent_id
                    && pending.request.model == prompt.model
                    && pending.ready
            })?;
        Some(Event::AgentProviderAttemptExecuteRequested(
            tau_proto::ProviderAttemptExecute {
                admission_id: pending.request.admission_id.clone(),
                prompt: prompt.clone(),
            },
        ))
    }

    /// Checks capability on the actual route, not an extension name.
    fn provider_requires_attempt_admission(&self, source: &tau_proto::ConnectionId) -> bool {
        self.extensions.entries.get(source).is_some_and(|entry| {
            entry
                .peer_capabilities
                .contains(&tau_proto::PeerCapability::ProviderAttemptAdmission)
        })
    }

    /// Gates ordinary inference before any immutable context watermark is
    /// chosen.
    pub(super) fn prepare_inference_attempt(
        &mut self,
        cid: &AgentId,
        selection: &InferenceDispatchSelection,
    ) -> bool {
        let existing_prompt = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| match &agent.turn.output_length_continuation {
                path_crate_agent::OutputLengthContinuationState::OwnerReady(continuation)
                | path_crate_agent::OutputLengthContinuationState::OwnerPending(continuation) => {
                    Some(continuation.plan.agent_prompt_id.clone())
                }
                _ => None,
            });
        self.prepare_attempt_for_agent(
            cid,
            &selection.model,
            selection.operation,
            existing_prompt.as_ref(),
            Some(selection.activation_cut),
        )
    }

    /// Reconciles waiting admissions after shared role or provider-route
    /// changes.
    pub(super) fn refresh_unclaimed_provider_attempts(&mut self) {
        let agents = self
            .prompt_coordination
            .provider_admission
            .pending
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for cid in agents {
            self.refresh_unclaimed_provider_attempt(&cid);
        }
    }

    /// Initial preparations follow selection. Standalone transactions already
    /// own their model and attempt, but may still need a new admission source.
    pub(super) fn refresh_unclaimed_provider_attempt(&mut self, cid: &AgentId) {
        if self.standalone_preparation_lost_route(cid) {
            self.release_provider_attempt_for_agent(cid);
            self.checkpoint_or_send_prompt(cid, None);
            return;
        }
        let Some(pending) = self.unclaimed_provider_attempt(cid) else {
            return;
        };
        let activation_cut = pending.activation_cut;
        let Ok(selection) = self.select_inference_dispatch(cid, activation_cut) else {
            return;
        };
        if selection.model == pending.request.model
            && self.provider_runtime.model_routes.get(&selection.model) == Some(&pending.source)
        {
            return;
        }
        self.release_provider_attempt_for_agent(cid);
        self.checkpoint_or_send_prompt(cid, activation_cut);
    }

    // Running covers preparation through execution. Standalone attempts never
    // claim an ordinary grant, so guard both pending and committed starts.
    fn standalone_preparation_lost_route(&self, cid: &AgentId) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        let path_crate_agent::ActivationDispatchState::Running {
            active_attempt_id,
            model,
            ..
        } = &agent.dispatch.activation_dispatch
        else {
            return false;
        };
        let Some(pending) = self.prompt_coordination.provider_admission.pending.get(cid) else {
            return false;
        };
        &pending.request.agent_prompt_id == active_attempt_id
            && self.provider_runtime.model_routes.get(model) != Some(&pending.source)
            && !self
                .prompt_coordination
                .prompt_runtime
                .pending_dispatches
                .contains(active_attempt_id)
            && self
                .session_runtime
                .agent_store
                .agent(pending.request.agent_id.as_str())
                .is_some_and(|tree| tree.prompt_started(active_attempt_id).is_none())
    }

    /// A manual UI start must carry through an activation already waiting for
    /// credentials, even though the projected turn is still idle.
    pub(super) fn has_initial_provider_preparation(&self, cid: &AgentId) -> bool {
        self.unclaimed_provider_attempt(cid).is_some()
    }

    // Standalone attempts can own a checkpoint without claiming an ordinary
    // prepared prompt ID.
    fn unclaimed_provider_attempt(&self, cid: &AgentId) -> Option<&PendingProviderAttempt> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let pending = self
            .prompt_coordination
            .provider_admission
            .pending
            .get(cid)?;
        (!pending.claimed
            && matches!(
                agent.dispatch.activation_dispatch,
                path_crate_agent::ActivationDispatchState::None
            ))
        .then_some(pending)
    }

    /// Reconcile an initial preparation after retiring divergent capacity
    /// owners. Committed provider retries own their successors independently.
    pub(super) fn reconcile_preparation_on_navigation(&mut self, cid: &AgentId) {
        let Some(pending) = self.unclaimed_provider_attempt(cid) else {
            return;
        };
        if self
            .prompt_coordination
            .provider_admission
            .retries
            .contains_key(cid)
        {
            return;
        }
        // Capacity recovery may already have folded input beyond the retained
        // checkpoint. Returning to that checkpoint must restore its exact cut.
        let retained = self
            .runtime_io
            .publication
            .capacity_rejected_activations
            .get(cid);
        if retained.is_some_and(|owner| {
            pending.activation_cut == Some(owner.activation_cut)
                && pending.request.model == owner.model
                && pending.request.operation == owner.operation
        }) {
            return;
        }
        let retry_cut = retained.map(|owner| owner.activation_cut);
        self.release_provider_attempt_for_agent(cid);
        // Ordinary navigation drains skip retained owners, and their capacity
        // edge already fired. Replace only this in-flight preparation.
        if let Some(cut) = retry_cut {
            self.checkpoint_or_send_prompt(cid, Some(cut));
        }
    }

    /// Gates an already committed owner, including standalone transactions and
    /// their resumed inference checkpoints, before materializing its context.
    pub(super) fn prepare_checkpointed_attempt(
        &mut self,
        cid: &AgentId,
        model: &ModelId,
        prompt_id: &AgentPromptId,
        operation: tau_proto::PromptOperation,
    ) -> bool {
        let activation_cut = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| match &agent.dispatch.activation_dispatch {
                path_crate_agent::ActivationDispatchState::DispatchUncertain {
                    dispatch, ..
                } => Some(dispatch.activation_cut),
                _ => None,
            });
        self.prepare_attempt_for_agent(cid, model, operation, Some(prompt_id), activation_cut)
    }

    /// Starts or observes one content-free preparation without choosing
    /// `through`.
    fn prepare_attempt_for_agent(
        &mut self,
        cid: &AgentId,
        model: &ModelId,
        operation: tau_proto::PromptOperation,
        existing_prompt: Option<&AgentPromptId>,
        activation_cut: Option<tau_proto::AgentHead>,
    ) -> bool {
        if self
            .prompt_coordination
            .provider_admission
            .retries
            .get(cid)
            .is_some_and(|retry| retry.waiting_for_capacity || retry.due > Instant::now())
        {
            return false;
        }
        let Some(source) = self.provider_runtime.model_routes.get(model).cloned() else {
            return true; // Existing unroutable-owner handling remains authoritative.
        };
        if !self.provider_requires_attempt_admission(&source) {
            return true;
        }
        if let Some(pending) = self.prompt_coordination.provider_admission.pending.get(cid) {
            return pending.source == source
                && pending.request.model == *model
                && pending.request.operation == operation
                && pending.ready;
        }
        let retry = self.prompt_coordination.provider_admission.retries.get(cid);
        if retry.is_some_and(|retry| retry.due > Instant::now()) {
            return false;
        }
        let manual_probe = retry.is_some_and(|retry| retry.manual_probe);
        let restore_profile = retry.is_some_and(|retry| retry.restore_profile);
        let retry_plan = retry.map(|retry| {
            (
                retry.failed.agent_prompt_id.clone(),
                retry.failed.retry.clone(),
            )
        });
        let interrupted_lineage = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_ref())
            .and_then(|id| self.session_runtime.agent_store.agent(id.as_str()))
            .and_then(|tree| {
                let checkpoint = tree.pending_interrupted_inference()?;
                (checkpoint.model == *model
                    && checkpoint.operation == operation
                    && Some(checkpoint.activation_cut) == activation_cut)
                    .then(|| {
                        (
                            tree.provider_episode_id(&checkpoint.agent_prompt_id)
                                .clone(),
                            tree.provider_retry_state(&checkpoint.agent_prompt_id)
                                .map_or(0, |failed| failed.retry.failed_attempts),
                        )
                    })
            });
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return false;
        };
        let Some(agent_id) = agent.identity.agent_id.clone() else {
            return false;
        };
        let prompt_id = retry_plan
            .as_ref()
            .map(|(_, plan)| plan.successor_agent_prompt_id.clone())
            .or_else(|| existing_prompt.cloned())
            .unwrap_or_else(|| {
                let id = AgentPromptId::parse(format!(
                    "ap-{agent_id}-{}",
                    agent.dispatch.next_prompt_index
                ))
                .expect("known-safe prompt identity");
                agent.dispatch.next_prompt_index =
                    agent.dispatch.next_prompt_index.saturating_add(1);
                id
            });
        let state = &mut self.prompt_coordination.provider_admission;
        state.next_id = state
            .next_id
            .checked_add(1)
            .expect("provider admission counter exhausted");
        let mut request = tau_proto::ProviderAttemptPreparation {
            admission_id: format!("admission-{}", state.next_id),
            agent_id,
            session_id: self.session_runtime.current_session_id.clone(),
            episode_id: prompt_id.clone(),
            agent_prompt_id: prompt_id,
            model: model.clone(),
            operation,
            attempt: tau_proto::ProviderAttempt::ONE,
            mode: tau_proto::ProviderAttemptPreparationMode::Initial,
        };
        if let Some((previous_agent_prompt_id, plan)) = retry_plan {
            request.episode_id = plan.episode_id;
            request.attempt = attempt_after_failures(plan.failed_attempts);
            request.mode = if manual_probe {
                tau_proto::ProviderAttemptPreparationMode::Manual {
                    previous_agent_prompt_id,
                }
            } else if restore_profile {
                tau_proto::ProviderAttemptPreparationMode::Initial
            } else {
                tau_proto::ProviderAttemptPreparationMode::Automatic {
                    previous_agent_prompt_id,
                }
            };
        } else if let Some((episode_id, failures)) = interrupted_lineage {
            request.episode_id = episode_id;
            request.attempt = attempt_after_failures(failures);
        }
        state.pending.insert(
            cid.clone(),
            PendingProviderAttempt {
                source: source.clone(),
                runtime_incarnation: agent.identity.runtime_incarnation,
                session_generation: self.session_runtime.current_session_generation,
                request: request.clone(),
                profile_epoch: None,
                ready: false,
                claimed: false,
                activation_cut,
                probe_generation: None,
                parked_until: None,
            },
        );
        let delivered = self
            .runtime_io
            .bus
            .send_to(
                &source,
                Some(crate::harness::harness_connection_id()),
                HarnessOutputMessage::deliver(Event::AgentProviderAttemptPrepareRequested(request)),
            )
            .is_ok_and(|report| !report.delivered_to.is_empty());
        if !delivered {
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.inline_compaction = None;
            }
            self.prompt_coordination
                .provider_admission
                .pending
                .remove(cid);
        }
        false
    }

    /// Claims the pre-reserved ID exactly once when checkpointing current
    /// context.
    pub(super) fn claim_prepared_prompt_id(&mut self, cid: &AgentId) -> Option<AgentPromptId> {
        let pending = self
            .prompt_coordination
            .provider_admission
            .pending
            .get_mut(cid)?;
        if !pending.ready || pending.claimed {
            return None;
        }
        pending.claimed = true;
        Some(pending.request.agent_prompt_id.clone())
    }

    /// Accepts only exact-source readiness for the current runtime incarnation.
    pub(super) fn process_provider_attempt_admission(
        &mut self,
        source: &tau_proto::ConnectionId,
        report: tau_proto::ProviderAttemptAdmissionReport,
    ) {
        let cid = self
            .prompt_coordination
            .provider_admission
            .pending
            .iter()
            .find(|(_, pending)| {
                pending.source == *source
                    && pending.request.admission_id == report.admission_id
                    && pending.request.model.provider == report.provider
            })
            .map(|(cid, _)| cid.clone());
        let Some(cid) = cid else { return };
        let pending = self
            .prompt_coordination
            .provider_admission
            .pending
            .get_mut(&cid)
            .expect("matched pending admission");
        let current = pending.session_generation == self.session_runtime.current_session_generation
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| {
                    agent.identity.runtime_incarnation == pending.runtime_incarnation
                });
        if !current {
            self.release_provider_attempt_for_agent(&cid);
            return;
        }
        // A parked grant has already been released. Only a fresh admission
        // after its deadline may accept preparation or readiness again.
        if pending.parked_until.is_some() {
            return;
        }
        if report.stage == tau_proto::ProviderAttemptAdmissionStage::Prepared {
            if pending.profile_epoch.is_none() {
                self.capture_provider_prepared(&cid, report.profile_epoch);
            }
            return;
        }
        if pending.profile_epoch != Some(report.profile_epoch) || pending.ready {
            return;
        }
        if self.park_cooled_provider_admission(&cid) {
            return;
        }
        let pending = self
            .prompt_coordination
            .provider_admission
            .pending
            .get_mut(&cid)
            .expect("current admission");
        pending.ready = true;
        let activation_cut = pending.activation_cut;
        self.checkpoint_or_send_prompt(&cid, activation_cut);
    }

    /// Abandons unused capacity without canceling any executed provider
    /// attempt.
    pub(super) fn release_provider_attempt_for_agent(&mut self, cid: &AgentId) {
        let Some(pending) = self
            .prompt_coordination
            .provider_admission
            .pending
            .remove(cid)
        else {
            return;
        };
        if let Some(due) = pending.parked_until {
            self.prompt_coordination
                .provider_admission
                .deadlines
                .remove(&(due, cid.clone()));
        }
        let _ = self.runtime_io.bus.send_to(
            &pending.source,
            Some(crate::harness::harness_connection_id()),
            HarnessOutputMessage::deliver(Event::AgentProviderAttemptReleaseRequested(
                tau_proto::ProviderAttemptRelease {
                    admission_id: pending.request.admission_id,
                },
            )),
        );
    }
}
