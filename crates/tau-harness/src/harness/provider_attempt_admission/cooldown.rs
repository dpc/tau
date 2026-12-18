//! Connection/profile-scoped cooldown evidence and content-free admission
//! parking.

use tau_provider::retry_policy::{RetryClass, stable_retry_hash};

use super::*;

/// Provider namespace within one exact connection incarnation.
type ProfileScope = (tau_proto::ConnectionId, tau_proto::ProviderName);

/// Exact provider cooldown evidence that an admitted success may clear.
#[derive(Clone)]
pub(in crate::harness) struct PreparedProviderProbe {
    /// Provider connection and namespace that own the evidence.
    scope: ProfileScope,
    /// Credential epoch observed for the attempt.
    epoch: u64,
    /// Failure generation the attempt was authorized to probe.
    generation: u64,
}

/// Shared cooldown authority, independent of any materialized request.
#[derive(Default)]
pub(super) struct ProviderCooldowns {
    /// Latest allocated profile epoch observed from each exact provider.
    epochs: HashMap<ProfileScope, u64>,
    /// Current failure evidence for that profile, never populated by quota
    /// events.
    evidence: HashMap<ProfileScope, CooldownEvidence>,
    /// Independent evidence generation, not a provider profile epoch.
    next_generation: u64,
}

/// One mutable profile lower bound against which manual probes are validated.
struct CooldownEvidence {
    /// Exact provider-local profile epoch that produced this evidence.
    epoch: u64,
    /// Monotonic evidence generation captured when manual credentials resolve.
    generation: u64,
    /// Common provider-contact boundary, before deterministic local jitter.
    not_before: Instant,
}

impl Harness {
    /// Live retry status includes the current shared bound without persisting
    /// it as an independent deadline that profile recovery cannot release.
    pub(in crate::harness) fn provider_attempt_cooldown_remaining(
        &self,
        cid: &AgentId,
    ) -> Duration {
        let state = &self.prompt_coordination.provider_admission;
        let Some(pending) = state.pending.get(cid) else {
            return Duration::ZERO;
        };
        let scope = (
            pending.source.clone(),
            pending.request.model.provider.clone(),
        );
        let Some(evidence) = state.cooldowns.evidence.get(&scope).filter(|evidence| {
            state.cooldowns.epochs.get(&scope) == Some(&evidence.epoch)
                && pending.profile_epoch == Some(evidence.epoch)
        }) else {
            return Duration::ZERO;
        };
        let jitter = Duration::from_millis(
            1 + stable_retry_hash(
                pending.request.episode_id.as_str(),
                u64::from(pending.request.attempt.get()) + 1,
            ) % 5_000,
        );
        provider_retry_work::retry_deadline(evidence.not_before, jitter)
            .saturating_duration_since(Instant::now())
    }

    /// Optional maintenance never bypasses a current request cooldown.
    pub(in crate::harness) fn provider_profile_is_cooling(
        &self,
        source: &tau_proto::ConnectionId,
        provider: &tau_proto::ProviderName,
    ) -> bool {
        let scope = (source.clone(), provider.clone());
        let cooldowns = &self.prompt_coordination.provider_admission.cooldowns;
        cooldowns.evidence.get(&scope).is_some_and(|evidence| {
            cooldowns.epochs.get(&scope) == Some(&evidence.epoch)
                && evidence.not_before > Instant::now()
        })
    }

    /// Removes connection-private grants and cooldown evidence on disconnect.
    /// Durable retry debt remains owned by its agent, never by the dead
    /// provider.
    pub(in crate::harness) fn disconnect_provider_admissions(
        &mut self,
        source: &tau_proto::ConnectionId,
    ) {
        let owners: Vec<_> = self
            .prompt_coordination
            .provider_admission
            .pending
            .iter()
            .filter(|(_, pending)| &pending.source == source)
            .map(|(cid, _)| cid.clone())
            .collect();
        for cid in owners {
            self.release_provider_attempt_for_agent(&cid);
            let state = &mut self.prompt_coordination.provider_admission;
            if let Some(retry) = state.retries.get(&cid) {
                state.deadlines.insert((retry.due, cid));
            }
        }
        let cooldowns = &mut self.prompt_coordination.provider_admission.cooldowns;
        cooldowns
            .epochs
            .retain(|(connection, _), _| connection != source);
        cooldowns
            .evidence
            .retain(|(connection, _), _| connection != source);
    }

    /// Clears shared evidence only for the credential-ready generation probed
    /// by this exact accepted, non-canceled finite attempt.
    pub(in crate::harness) fn complete_provider_probe(
        &mut self,
        cid: &AgentId,
        prompt: &AgentPromptId,
    ) {
        if let Some(probe) = self.prepare_provider_probe(cid, prompt) {
            self.complete_prepared_provider_probe(probe);
        }
    }

    /// Capture an attempt's proof before route cleanup if its success still
    /// depends on which bounded terminal can commit.
    pub(in crate::harness) fn prepare_provider_probe(
        &self,
        cid: &AgentId,
        prompt: &AgentPromptId,
    ) -> Option<PreparedProviderProbe> {
        let pending = self
            .prompt_coordination
            .provider_admission
            .pending
            .get(cid)
            .filter(|pending| &pending.request.agent_prompt_id == prompt)?;
        Some(PreparedProviderProbe {
            scope: (
                pending.source.clone(),
                pending.request.model.provider.clone(),
            ),
            epoch: pending.profile_epoch?,
            generation: pending.probe_generation?,
        })
    }

    /// Apply a successful probe only to the exact still-current evidence.
    pub(in crate::harness) fn complete_prepared_provider_probe(
        &mut self,
        probe: PreparedProviderProbe,
    ) {
        let PreparedProviderProbe {
            scope,
            epoch,
            generation,
        } = probe;
        let state = &mut self.prompt_coordination.provider_admission;
        let release = state
            .cooldowns
            .evidence
            .get(&scope)
            .is_some_and(|evidence| {
                epoch == evidence.epoch
                    && generation == evidence.generation
                    && state.cooldowns.epochs.get(&scope) == Some(&evidence.epoch)
            });
        if !release {
            return;
        }
        state.cooldowns.evidence.remove(&scope);
        let parked: Vec<_> = state
            .pending
            .iter()
            .filter(|(_, pending)| {
                pending.source == scope.0
                    && pending.request.model.provider == scope.1
                    && pending.parked_until.is_some()
            })
            .map(|(cid, _)| cid.clone())
            .collect();
        for cid in parked {
            self.schedule_released_provider_attempt(&cid);
        }
    }

    /// Accepts profile observations only through the current-source report
    /// path.
    pub(in crate::harness) fn process_provider_profile_epoch(
        &mut self,
        source: &tau_proto::ConnectionId,
        report: tau_proto::ProviderProfileEpochReport,
    ) {
        if report.profile_epoch == 0 {
            return;
        }
        let state = &mut self.prompt_coordination.provider_admission;
        let scope = (source.clone(), report.provider);
        let epoch = state.cooldowns.epochs.entry(scope.clone()).or_default();
        if report.profile_epoch <= *epoch {
            return;
        }
        *epoch = report.profile_epoch;
        state.cooldowns.evidence.remove(&scope);
        let parked: Vec<_> = state
            .pending
            .iter()
            .filter(|(_, pending)| {
                pending.source == scope.0
                    && pending.request.model.provider == scope.1
                    && pending.parked_until.is_some()
            })
            .map(|(cid, _)| cid.clone())
            .collect();
        for cid in parked {
            self.schedule_released_provider_attempt(&cid);
        }
    }

    /// Spreads released peers without shortening their independent retry
    /// bounds.
    fn schedule_released_provider_attempt(&mut self, cid: &AgentId) {
        let state = &mut self.prompt_coordination.provider_admission;
        let Some(pending) = state.pending.get_mut(cid) else {
            return;
        };
        let Some(previous) = pending.parked_until else {
            return;
        };
        let jitter = Duration::from_millis(
            1 + stable_retry_hash(
                pending.request.episode_id.as_str(),
                u64::from(pending.request.attempt.get()),
            ) % 5_000,
        );
        let mut due = provider_retry_work::retry_deadline(Instant::now(), jitter);
        if let Some(retry) = state.retries.get(cid) {
            due = due.max(retry.due);
        }
        state.deadlines.remove(&(previous, cid.clone()));
        pending.parked_until = Some(due);
        state.deadlines.insert((due, cid.clone()));
    }

    /// Derives a lower bound from current evidence without allowing stale
    /// profiles or old manual probes to waive a newer cooldown.
    fn admission_cooldown_due(&self, pending: &PendingProviderAttempt) -> Option<Instant> {
        let scope = (
            pending.source.clone(),
            pending.request.model.provider.clone(),
        );
        let evidence = self
            .prompt_coordination
            .provider_admission
            .cooldowns
            .evidence
            .get(&scope)?;
        if pending.profile_epoch != Some(evidence.epoch)
            || evidence.not_before <= Instant::now()
            || matches!(
                pending.request.mode,
                tau_proto::ProviderAttemptPreparationMode::Manual { .. }
            )
        {
            return None;
        }
        let jitter = Duration::from_millis(
            1 + stable_retry_hash(
                pending.request.episode_id.as_str(),
                u64::from(pending.request.attempt.get()),
            ) % 5_000,
        );
        Some(provider_retry_work::retry_deadline(
            evidence.not_before,
            jitter,
        ))
    }

    /// Captures probe evidence at credential resolution rather than worker
    /// grant.
    pub(super) fn capture_provider_prepared(&mut self, cid: &AgentId, epoch: u64) {
        let state = &mut self.prompt_coordination.provider_admission;
        let Some(pending) = state.pending.get_mut(cid) else {
            return;
        };
        pending.profile_epoch = Some(epoch);
        if matches!(
            pending.request.mode,
            tau_proto::ProviderAttemptPreparationMode::Manual { .. }
        ) {
            pending.probe_generation = state
                .cooldowns
                .evidence
                .get(&(
                    pending.source.clone(),
                    pending.request.model.provider.clone(),
                ))
                .filter(|evidence| evidence.epoch == epoch && evidence.not_before > Instant::now())
                .map(|evidence| evidence.generation);
        }
    }

    /// Releases a worker grant whenever mutable shared evidence still blocks
    /// it.
    pub(super) fn park_cooled_provider_admission(&mut self, cid: &AgentId) -> bool {
        let Some(pending) = self.prompt_coordination.provider_admission.pending.get(cid) else {
            return false;
        };
        let scope = (
            pending.source.clone(),
            pending.request.model.provider.clone(),
        );
        let stale_profile = self
            .prompt_coordination
            .provider_admission
            .cooldowns
            .epochs
            .get(&scope)
            .copied()
            != pending.profile_epoch;
        let due = if stale_profile {
            Some(Instant::now())
        } else {
            self.admission_cooldown_due(pending)
        };
        let Some(due) = due else {
            return false;
        };
        let message =
            Event::AgentProviderAttemptReleaseRequested(tau_proto::ProviderAttemptRelease {
                admission_id: pending.request.admission_id.clone(),
            });
        let source = pending.source.clone();
        let state = &mut self.prompt_coordination.provider_admission;
        let pending = state.pending.get_mut(cid).expect("pending admission");
        if let Some(previous) = pending.parked_until.replace(due) {
            state.deadlines.remove(&(previous, cid.clone()));
        }
        if let Some(retry) = state.retries.get(cid) {
            state.deadlines.remove(&(retry.due, cid.clone()));
        }
        pending.ready = false;
        state.deadlines.insert((due, cid.clone()));
        let _ = self.runtime_io.bus.send_to(
            &source,
            Some(crate::harness::harness_connection_id()),
            HarnessOutputMessage::deliver(message),
        );
        if stale_profile {
            self.resume_parked_provider_attempt(cid);
        }
        true
    }

    /// Restarts credential preparation after a content-free wait, retaining
    /// only episode ownership and its pre-minted finite attempt ID.
    pub(in crate::harness) fn resume_parked_provider_attempt(&mut self, cid: &AgentId) {
        let state = &mut self.prompt_coordination.provider_admission;
        let Some(pending) = state.pending.get_mut(cid) else {
            return;
        };
        if pending.claimed {
            return;
        }
        let Some(previous) = pending.parked_until.take() else {
            return;
        };
        state.deadlines.remove(&(previous, cid.clone()));
        let now = Instant::now();
        if let Some(retry) = state.retries.get(cid).filter(|retry| retry.due > now) {
            pending.parked_until = Some(retry.due);
            state.deadlines.insert((retry.due, cid.clone()));
            return;
        }
        state.next_id = state
            .next_id
            .checked_add(1)
            .expect("provider admission counter exhausted");
        pending.request.admission_id = format!("admission-{}", state.next_id);
        pending.profile_epoch = None;
        pending.probe_generation = None;
        pending.ready = false;
        let source = pending.source.clone();
        let request = pending.request.clone();
        let _ = self.runtime_io.bus.send_to(
            &source,
            Some(crate::harness::harness_connection_id()),
            HarnessOutputMessage::deliver(Event::AgentProviderAttemptPrepareRequested(request)),
        );
    }

    /// Returns true for profile-scoped delays, whether installed or already
    /// superseded. Only unscoped hints belong in the independent retry delay.
    pub(in crate::harness) fn handle_profile_cooldown(
        &mut self,
        cid: &AgentId,
        class: RetryClass,
        delay: Duration,
    ) -> bool {
        if !class.shares_cooldown() {
            return false;
        }
        let state = &mut self.prompt_coordination.provider_admission;
        let Some(pending) = state.pending.get(cid) else {
            return false;
        };
        let scope = (
            pending.source.clone(),
            pending.request.model.provider.clone(),
        );
        let Some(epoch) = pending.profile_epoch else {
            return false;
        };
        if state.cooldowns.epochs.get(&scope) != Some(&epoch) {
            return true;
        }
        state.cooldowns.next_generation = state
            .cooldowns
            .next_generation
            .checked_add(1)
            .expect("cooldown evidence generation exhausted");
        let generation = state.cooldowns.next_generation;
        let now = Instant::now();
        let not_before = provider_retry_work::retry_deadline(now, delay);
        let evidence = state
            .cooldowns
            .evidence
            .entry(scope.clone())
            .or_insert(CooldownEvidence {
                epoch,
                generation,
                not_before,
            });
        evidence.generation = generation;
        evidence.not_before = evidence.not_before.max(not_before);
        let cancellations = self
            .provider_runtime
            .cache_residency
            .cancel_provider_cooldown(&scope.0, &scope.1);
        self.send_cache_refresh_cancellations(cancellations);
        true
    }
}
