//! Content-free credential preparation and single-use finite worker grants.

use super::*;

#[cfg(test)]
mod tests;

/// Provider-private admission state; no prepared entry contains prompt context.
#[derive(Default)]
pub(super) struct ProviderAdmissionState {
    /// Credential-ready requests waiting for finite worker capacity.
    queued: VecDeque<PreparedProviderAttempt>,
    /// Single-use grants reserving capacity until execution or explicit
    /// release.
    ready: BTreeMap<String, PreparedProviderAttempt>,
    /// Public counters allocated independently of private identity hashes.
    epochs: BTreeMap<ProviderName, u64>,
    /// Profile changes awaiting publication to the owning harness connection.
    changed: BTreeSet<ProviderName>,
    /// Executing attempt ownership, retained until its finite outcome.
    /// A retired episode still owns cancellation but cannot restore pins.
    executing: BTreeMap<tau_proto::AgentPromptId, Option<tau_proto::ProviderAttemptPreparation>>,
    /// Account anchors only, with no failed request payload retained.
    pins: BTreeMap<tau_proto::AgentPromptId, provider_episode_pins::ProviderEpisodePins>,
}

/// One resolved private backend waiting for a fresh harness materialization.
struct PreparedProviderAttempt {
    /// Content-free harness ownership and immutable attempt policy.
    request: tau_proto::ProviderAttemptPreparation,
    /// Freshly resolved backend, including private credentials.
    backend: PromptBackend,
    /// Epoch captured at credential preparation, not at eventual execution.
    epoch: u64,
    /// Refusal resolved at preparation, emitted only after exact execution
    /// claim.
    refusal: Option<&'static str>,
    /// Content-free timing carried from preparation through finite dispatch.
    receipt_observation: Option<ReceiptObservation>,
}

impl ProviderAdmissionState {
    /// Drops account pins only after the finite episode terminalizes.
    pub(super) fn finish(&mut self, prompt: &tau_proto::AgentPromptId) {
        if let Some(Some(request)) = self.executing.remove(prompt) {
            self.pins.remove(&request.episode_id);
        }
    }

    /// The harness can exhaust an episode locally without a provider terminal.
    /// A validated Execute (not Prepare or Release) supersedes older episodes.
    pub(super) fn retire_episodes(
        &mut self,
        agent: &tau_proto::AgentId,
        keep: Option<&tau_proto::AgentPromptId>,
    ) {
        self.pins
            .retain(|episode, pins| &pins.agent_id != agent || Some(episode) == keep);
        for owner in self.executing.values_mut() {
            if owner.as_ref().is_some_and(|request| {
                &request.agent_id == agent && Some(&request.episode_id) != keep
            }) {
                *owner = None;
            }
        }
    }

    /// Releases every unexecuted grant during transport/session teardown.
    pub(super) fn clear_unexecuted(&mut self) {
        for prepared in self.queued.iter_mut().chain(self.ready.values_mut()) {
            finish_receipt_canceled(&mut prepared.receipt_observation);
        }
        self.queued.clear();
        self.ready.clear();
        self.pins.clear();
    }

    /// Returns whether a finite worker still owns cancellation arbitration.
    pub(super) fn is_executing(&self, prompt: &tau_proto::AgentPromptId) -> bool {
        self.executing.contains_key(prompt)
    }

    /// Drops the account anchor when credential admission ends in cancellation.
    pub(super) fn remove_pin(&mut self, episode_id: &tau_proto::AgentPromptId) {
        self.pins.remove(episode_id);
    }

    /// Reports whether cancellation retired a grant, queued request or retry
    /// pin.
    pub(super) fn cancel(&mut self, prompt: &tau_proto::AgentPromptId) -> bool {
        let pins_before = self.pins.len();
        let episodes: BTreeSet<_> = self
            .queued
            .iter()
            .chain(self.ready.values())
            .filter(|prepared| &prepared.request.agent_prompt_id == prompt)
            .map(|prepared| prepared.request.episode_id.clone())
            .collect();
        self.pins.retain(|episode, pins| {
            episode != prompt && &pins.failed_attempt != prompt && !episodes.contains(episode)
        });
        self.queued.retain_mut(|prepared| {
            let keep = &prepared.request.agent_prompt_id != prompt;
            if !keep {
                finish_receipt_canceled(&mut prepared.receipt_observation);
            }
            keep
        });
        self.ready.retain(|_, prepared| {
            let keep = &prepared.request.agent_prompt_id != prompt;
            if !keep {
                finish_receipt_canceled(&mut prepared.receipt_observation);
            }
            keep
        });
        !episodes.is_empty() || self.pins.len() < pins_before
    }

    /// Allocates epochs without exposing credential-derived identity values.
    pub(super) fn observe_profile(&mut self, provider: &ProviderName, changed: bool) {
        let epoch = self.epochs.entry(provider.clone()).or_default();
        if *epoch == 0 || changed {
            *epoch = epoch
                .checked_add(1)
                .expect("provider profile epoch exhausted");
            self.changed.insert(provider.clone());
        }
    }

    /// Drops a queued or reserved grant without canceling any executed work.
    pub(super) fn release(&mut self, admission_id: &str) {
        self.queued.retain_mut(|prepared| {
            let keep = prepared.request.admission_id != admission_id;
            if !keep {
                finish_receipt_canceled(&mut prepared.receipt_observation);
            }
            keep
        });
        if let Some(mut prepared) = self.ready.remove(admission_id) {
            finish_receipt_canceled(&mut prepared.receipt_observation);
        }
    }

    /// Publishes profile changes before any readiness observation can use them.
    fn publish_epochs(&mut self, handle: &ClientHandle) -> ClientResult<()> {
        while let Some(provider) = self.changed.first().cloned() {
            handle.emit_transient(Event::ProviderProfileEpochReported(
                tau_proto::ProviderProfileEpochReport {
                    profile_epoch: self.epochs[&provider],
                    provider: provider.clone(),
                },
            ))?;
            self.changed.remove(&provider);
        }
        Ok(())
    }
}

impl<F> ProviderRuntime<F>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    /// Releases both credential-pending and capacity-pending preparation.
    pub(super) fn release_provider_attempt(&mut self, admission_id: &str) {
        self.provider_admission.release(admission_id);
        if let Some(index) = self
            .credential_admission
            .admissions
            .iter()
            .position(|admission| {
                matches!(&admission.kind,
                PendingPromptAdmissionKind::Preparation(request)
                if request.admission_id == admission_id)
            })
            && let Some(mut admission) = self.credential_admission.admissions.remove(index)
        {
            self.cancel_admission_deadlines(&admission);
            finish_receipt_canceled(&mut admission.receipt_observation);
            if let Some(key) = admission.oauth_refresh {
                self.prune_unreferenced_prompt_oauth(&key);
            }
            self.cancel_unobserved_grok_refreshes();
        }
    }

    /// Consumes one exact grant before admitting a materialized finite attempt.
    pub(super) fn execute_provider_attempt(
        &mut self,
        execute: tau_proto::ProviderAttemptExecute,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let Some(mut prepared) = self.provider_admission.ready.remove(&execute.admission_id) else {
            return Ok(());
        };
        let request = prepared.request;
        let prompt = execute.prompt;
        if request.agent_prompt_id != prompt.agent_prompt_id
            || request.agent_id != prompt.agent_id
            || request.session_id != prompt.session_id
            || request.model != prompt.model
            || request.operation != prompt.operation
        {
            return Err(ClientError::handler(
                "provider attempt grant does not match prompt",
            ));
        }
        self.provider_admission
            .retire_episodes(&request.agent_id, Some(&request.episode_id));
        let prompt = materialize_prompt(prompt);
        trace_provider_prompt(&prompt, &prompt.agent_prompt_id);
        if self.cancellation.take_canceled(&prompt.agent_prompt_id) {
            finish_receipt_canceled(&mut prepared.receipt_observation);
            self.provider_admission.pins.remove(&request.episode_id);
            return self.finish_canceled_prompt(
                &prompt.agent_prompt_id,
                &prompt,
                request.attempt,
                handle,
            );
        }
        if let Some(reason) = prepared.refusal {
            finish_receipt_canceled(&mut prepared.receipt_observation);
            self.provider_admission.pins.remove(&request.episode_id);
            let mut finished = simple_finished(
                prompt.agent_prompt_id,
                prompt.agent_id,
                prompt.originator,
                reason,
            );
            finished.provider_attempt = request.attempt;
            return handle.emit_transient(Event::ProviderResponseFinishedReported(finished));
        }
        let backend = prepared.backend;
        let mut pinned_chatgpt_identity = match &backend {
            PromptBackend::Responses(config) => Some(config.chatgpt_retry_identity()),
            _ => None,
        };
        let mut pinned_grok_identity = grok::RetryIdentity::from_backend(&backend);
        if !matches!(
            request.mode,
            tau_proto::ProviderAttemptPreparationMode::Initial
        ) && let Some(pins) = self.provider_admission.pins.remove(&request.episode_id)
            && (pins.chatgpt.is_some() || pins.grok.is_some())
        {
            // Keep the first usable identity across manual probes and missing
            // credentials. An unavailable predecessor alone provides no anchor.
            pinned_chatgpt_identity = pins.chatgpt;
            pinned_grok_identity = pins.grok;
        }
        let mut writer = handle_report_sink(handle);
        write_prompt_submitted(&prompt.agent_prompt_id, &prompt.originator, &mut writer)
            .map_err(|error| ClientError::handler(error.to_string()))?;
        let mut job = PromptJob {
            dispatch_to_first_semantic_us: None,
            agent_prompt_id: prompt.agent_prompt_id.clone(),
            debug_provider_requests: debug_provider_requests_for(
                &prompt.session_id,
                &self.diagnostics.session_debug_allowed,
            ),
            pinned_grok_identity,
            profile_identity: backend_profile_identity(&backend),
            pinned_chatgpt_identity,
            prompt,
            backend,
            attempt: request.attempt,
            observed_backend: None,
            terminal_accounting: None,
            ws_pool_delta: None,
            cancel_generation: self.cancel_generation,
            receipt_observation: prepared.receipt_observation,
        };
        self.provider_admission
            .executing
            .insert(job.agent_prompt_id.clone(), Some(request));
        // A canonical 401 can overtake both the capacity queue and Ready.
        // Leave forced refresh to the next credential preparation.
        if matches!(
            job.backend,
            PromptBackend::Responses(_) | PromptBackend::ForwardedChatgpt(_)
        ) && let Some(identity) = job.profile_identity
            && self
                .oauth_refresh_rejections
                .is_unauthorized(&job.prompt.model.provider, identity)
        {
            return self.report_finite_failure(
                &mut job,
                &RetryDecision::new(RetryClass::Auth),
                None,
                handle,
            );
        }
        // An inconclusive credential read precedes all remote work. Report it
        // at the normal Execute boundary so the harness owns retry and backoff.
        if let PromptBackend::Unavailable {
            reason: UnavailableReason::CredentialRead(detail),
        } = job.backend
        {
            return self.report_finite_failure(
                &mut job,
                &RetryDecision::new(RetryClass::Transport),
                Some(detail),
                handle,
            );
        }
        let context = self.prompt_worker_context();
        start_prompt_job(job, &mut self.active_prompts, &context);
        Ok(())
    }

    /// Reports a finite retry-safe failure without retaining the materialized
    /// job.
    pub(super) fn report_finite_failure(
        &mut self,
        job: &mut PromptJob,
        decision: &RetryDecision,
        detail: Option<&str>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let Some(request) = self
            .provider_admission
            .executing
            .remove(&job.agent_prompt_id)
        else {
            return Err(tau_client::ClientError::handler(
                "finite provider failure has no executing admission".to_owned(),
            ));
        };
        if let Some(request) = request {
            self.provider_admission.pins.insert(
                request.episode_id,
                provider_episode_pins::ProviderEpisodePins {
                    agent_id: request.agent_id,
                    failed_attempt: job.agent_prompt_id.clone(),
                    chatgpt: job.pinned_chatgpt_identity.take(),
                    grok: job.pinned_grok_identity.take(),
                },
            );
        }
        let accounting = job.terminal_accounting.take().unwrap_or_default();
        let error = detail.map(str::to_owned).or_else(|| match &job.backend {
            PromptBackend::Unavailable {
                reason: UnavailableReason::LoginRequired(provider),
            } => Some(match self.configuration.extension_instance.as_ref() {
                Some(instance) => format!(
                    "provider {provider} is not logged in; run {}",
                    provider_login_command(instance, provider)
                ),
                None => format!("provider {provider} requires login"),
            }),
            _ => None,
        });
        handle.emit_transient(Event::ProviderAttemptFailedReported(
            tau_proto::ProviderAttemptFailedReport {
                incomplete_thinking: decision.class == RetryClass::IncompleteThinking,
                dispatch_to_first_semantic_us: job.dispatch_to_first_semantic_us,
                agent_prompt_id: job.agent_prompt_id.clone(),
                agent_id: job.prompt.agent_id.clone(),
                category: retry_status::retry_class_provider_category(decision.class),
                retry_after_millis: decision
                    .retry_after
                    .map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)),
                error,
                usage: accounting.usage,
                backend: job.observed_backend.take(),
                provider_response_id: accounting.provider_response_id,
                ws_pool_delta: job.ws_pool_delta.take(),
            },
        ))?;
        Ok(())
    }

    /// Resolves only credentials; prompt context remains owned by the harness.
    pub(super) fn prepare_provider_attempt(
        &mut self,
        request: tau_proto::ProviderAttemptPreparation,
    ) -> ClientResult<()> {
        self.prewarm_supervisor.cancel_key(&PrewarmKey {
            provider: request.model.provider.clone(),
            agent_id: request.agent_id.clone(),
            refresh_id: None,
        });
        self.retire_canceled_prewarms();
        self.start_provider_credential_read(PendingPromptAdmissionKind::Preparation(request))
    }

    /// Captures the credential boundary before joining the capacity FIFO.
    pub(super) fn finish_provider_preparation(
        &mut self,
        request: tau_proto::ProviderAttemptPreparation,
        profiles: &mut BuiltinProviderProfiles,
        mut receipt_observation: Option<ReceiptObservation>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let quota_started = receipt_observation.as_ref().map(|_| Instant::now());
        let backend = self.resolve_admitted_backend_with_quota(&request.model, profiles, handle)?;
        if let (Some(observation), Some(started)) = (receipt_observation.as_mut(), quota_started) {
            observation.quota_resolved(started.elapsed());
        }
        self.queue_provider_preparation(request, backend, receipt_observation, handle)
    }

    /// Queue a resolved or unavailable attempt in preparation order.
    pub(super) fn queue_provider_preparation(
        &mut self,
        request: tau_proto::ProviderAttemptPreparation,
        backend: PromptBackend,
        mut receipt_observation: Option<ReceiptObservation>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if let Some(observation) = receipt_observation.as_mut() {
            observation.queued(self.provider_admission.queued.len().saturating_add(1));
        }
        self.provider_admission.publish_epochs(handle)?;
        let epoch = self.provider_admission.epochs[&request.model.provider];
        let refusal = match &request.mode {
            tau_proto::ProviderAttemptPreparationMode::Automatic {
                previous_agent_prompt_id,
            } => {
                let pins = self.provider_admission.pins.get(&request.episode_id);
                (!pins.is_some_and(|pins| {
                    &pins.failed_attempt == previous_agent_prompt_id && pins.matches(&backend)
                }))
                .then_some("provider account continuity changed; automatic retry refused")
            }
            _ => None,
        };
        handle.emit_transient(Event::ProviderAttemptAdmissionReported(
            tau_proto::ProviderAttemptAdmissionReport {
                admission_id: request.admission_id.clone(),
                provider: request.model.provider.clone(),
                profile_epoch: epoch,
                stage: tau_proto::ProviderAttemptAdmissionStage::Prepared,
            },
        ))?;
        self.provider_admission
            .queued
            .push_back(PreparedProviderAttempt {
                request,
                backend,
                epoch,
                refusal,
                receipt_observation,
            });
        Ok(())
    }

    /// Reserves bounded capacity, without retaining or executing prompt
    /// context.
    pub(super) fn grant_provider_attempts(&mut self, handle: &ClientHandle) -> ClientResult<()> {
        self.provider_admission.publish_epochs(handle)?;
        while !self.input_closed
            && self.active_prompts + self.provider_admission.ready.len()
                < self.prompt_concurrency_limit
        {
            let Some(prepared) = self.provider_admission.queued.pop_front() else {
                break;
            };
            let request = &prepared.request;
            handle.emit_transient(Event::ProviderAttemptAdmissionReported(
                tau_proto::ProviderAttemptAdmissionReport {
                    admission_id: request.admission_id.clone(),
                    provider: request.model.provider.clone(),
                    profile_epoch: prepared.epoch,
                    stage: tau_proto::ProviderAttemptAdmissionStage::Ready,
                },
            ))?;
            self.provider_admission
                .ready
                .insert(request.admission_id.clone(), prepared);
        }
        Ok(())
    }
}
