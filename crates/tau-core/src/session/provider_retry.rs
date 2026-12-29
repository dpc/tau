//! Canonical finite-attempt closure and single-successor retry ownership.

use super::*;

/// Replay-derived failed attempts and their uniquely reserved successors.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct ProviderRetryFold {
    /// Failed finite attempts and their atomically committed retry obligations.
    pub(super) failures: BTreeMap<tau_proto::AgentPromptId, tau_proto::ProviderAttemptFailed>,
    /// Exact predecessor of each pre-minted retry attempt.
    pub(super) sources: BTreeMap<tau_proto::AgentPromptId, tau_proto::AgentPromptId>,
}

impl AgentTree {
    /// Whether a materialized attempt still owns an unfinished operation.
    /// Admission of a raw report cannot revive a canceled or completed owner.
    #[must_use]
    pub fn provider_attempt_is_unresolved(&self, prompt: &tau_proto::AgentPromptId) -> bool {
        match self
            .prompt_starts
            .get(prompt)
            .map(|started| started.operation)
        {
            Some(tau_proto::PromptOperation::Inference) => self
                .inference_dispatches
                .get(prompt)
                .is_some_and(|owner| !owner.finished),
            Some(tau_proto::PromptOperation::StandaloneCompaction) => {
                let episode = self.provider_episode_id(prompt);
                self.compaction_transactions.values().any(|transaction| {
                    &transaction.started.compact_prompt_id == episode
                        && transaction.outcome.is_none()
                        && transaction.standalone_rejection.is_none()
                })
            }
            None => false,
        }
    }

    /// Returns the captured dispatch of a failed ordinary attempt.
    #[must_use]
    pub fn provider_retry_checkpoint(
        &self,
        failed_prompt: &tau_proto::AgentPromptId,
    ) -> Option<&tau_proto::AgentInferenceDispatchStarted> {
        self.provider_retries.failures.get(failed_prompt)?;
        self.inference_dispatches
            .get(failed_prompt)
            .map(|dispatch| &dispatch.checkpoint)
    }
    /// Returns the committed failure that reserved this successor's identity.
    #[must_use]
    pub fn provider_retry_source(
        &self,
        successor: &tau_proto::AgentPromptId,
    ) -> Option<&tau_proto::ProviderAttemptFailed> {
        self.provider_retries
            .failures
            .get(self.provider_retries.sources.get(successor)?)
    }

    /// Returns the committed retry obligation for an exact failed attempt.
    #[must_use]
    pub fn provider_attempt_failure(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<&tau_proto::ProviderAttemptFailed> {
        self.provider_retries.failures.get(prompt_id)
    }

    /// Latest observed failure inherited by this attempt, including through an
    /// output-free interrupted continuation. This is not successor
    /// authorization.
    #[must_use]
    pub fn provider_retry_state(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<&tau_proto::ProviderAttemptFailed> {
        self.provider_retry_source(prompt_id).or_else(|| {
            self.provider_retries.failures.get(
                self.inference_dispatches
                    .get(prompt_id)?
                    .retry_failure_source
                    .as_ref()?,
            )
        })
    }

    /// Whether cancellation can still retire this exact retry obligation.
    pub(super) fn provider_retry_is_unclaimed(&self, prompt_id: &tau_proto::AgentPromptId) -> bool {
        self.provider_retries
            .failures
            .get(prompt_id)
            .is_some_and(|failed| {
                !self
                    .prompt_starts
                    .contains_key(&failed.retry.successor_agent_prompt_id)
                    && !self
                        .inference_dispatches
                        .contains_key(&failed.retry.successor_agent_prompt_id)
            })
    }

    /// Resolves a finite attempt to its stable episode identity.
    ///
    /// Each successor records the first prompt, so lookup does not walk an
    /// unbounded retry chain.
    #[must_use]
    pub fn provider_episode_id<'a>(
        &'a self,
        prompt_id: &'a tau_proto::AgentPromptId,
    ) -> &'a tau_proto::AgentPromptId {
        self.inference_dispatches
            .get(prompt_id)
            .map(|dispatch| &dispatch.retry_episode_id)
            .or_else(|| {
                self.provider_retry_source(prompt_id)
                    .map(|source| &source.retry.episode_id)
            })
            .unwrap_or(prompt_id)
    }

    /// Returns an unclaimed ordinary retry only on its owning selected branch.
    #[must_use]
    pub fn pending_inference_retry(&self) -> Option<&tau_proto::ProviderAttemptFailed> {
        let failed = self.selected_inference_retry_failure()?;
        self.inference_dispatches
            .get(&failed.agent_prompt_id)?
            .cancelled_terminal_head
            .is_none()
            .then_some(failed)
    }

    /// Returns the latest selected failed inference without a successor
    /// checkpoint, including during its cancellation reaction. The branch
    /// includes deferred input released at failure. Use
    /// `pending_inference_retry` for scheduling.
    #[must_use]
    pub fn selected_inference_retry_failure(&self) -> Option<&tau_proto::ProviderAttemptFailed> {
        let dispatch = self
            .inference_dispatches
            .get(self.inference_dispatch_order.last()?)?;
        let failed = self
            .provider_retries
            .failures
            .get(&dispatch.checkpoint.agent_prompt_id)?;
        (!self
            .inference_dispatches
            .contains_key(&failed.retry.successor_agent_prompt_id)
            && self.is_ancestor_head(
                dispatch.retry_terminal_head?,
                self.head.map_or(AgentHead::Root, AgentHead::Node),
            ))
        .then_some(failed)
    }

    /// Validates refreshed ordinary ownership against its immutable
    /// predecessor.
    pub(super) fn validate_retry_checkpoint(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
        failed: &tau_proto::ProviderAttemptFailed,
    ) -> Result<(), AgentEventValidationError> {
        let Some(source) = self.inference_dispatches.get(&failed.agent_prompt_id) else {
            return Err(AgentEventValidationError::new(
                "ordinary retry checkpoint references a non-inference attempt",
            ));
        };
        if self.inference_dispatch_order.last() != Some(&failed.agent_prompt_id)
            || source.cancelled_terminal_head.is_some()
            || checkpoint.transaction_id.is_some()
            || checkpoint.model != source.checkpoint.model
            || checkpoint.operation != source.checkpoint.operation
            || checkpoint.activation_cut != source.checkpoint.activation_cut
            || checkpoint.output_length_continuation != source.checkpoint.output_length_continuation
            || !source
                .retry_terminal_head
                .is_some_and(|head| self.is_ancestor_head(head, checkpoint.through))
        {
            return Err(AgentEventValidationError::new(
                "retry checkpoint changed its episode or crossed the owning branch",
            ));
        }
        self.validate_inference_prompt_id_unique(checkpoint)
    }

    /// Checks a failed-attempt boundary before either live append or replay.
    pub(super) fn validate_provider_attempt_failed(
        &self,
        failed: &tau_proto::ProviderAttemptFailed,
    ) -> Result<(), AgentEventValidationError> {
        let invalid = || {
            AgentEventValidationError::new(
                "provider attempt failure requires one unresolved materialized owner and a fresh exact successor",
            )
        };
        if !self.provider_attempt_is_unresolved(&failed.agent_prompt_id) {
            return Err(invalid());
        }
        if self
            .provider_retries
            .failures
            .contains_key(&failed.agent_prompt_id)
            || &failed.retry.episode_id != self.provider_episode_id(&failed.agent_prompt_id)
            || failed.retry.successor_agent_prompt_id == failed.agent_prompt_id
            || self
                .prompt_starts
                .contains_key(&failed.retry.successor_agent_prompt_id)
            || self
                .inference_dispatches
                .contains_key(&failed.retry.successor_agent_prompt_id)
            || self
                .provider_retries
                .sources
                .contains_key(&failed.retry.successor_agent_prompt_id)
            || self.compaction_transactions.values().any(|transaction| {
                transaction.started.compact_prompt_id == failed.retry.successor_agent_prompt_id
            })
        {
            return Err(invalid());
        }
        let expected_failures = self
            .provider_retry_state(&failed.agent_prompt_id)
            .map_or(Some(1), |source| {
                source.retry.failed_attempts.checked_add(1)
            });
        if expected_failures != Some(failed.retry.failed_attempts) {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
