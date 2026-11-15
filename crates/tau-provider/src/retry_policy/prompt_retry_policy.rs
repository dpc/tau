//! Operation-specific retry budgets, independent of scheduling ownership.

use std::time::Duration;

use super::RetryClass;

/// Retry-attempt authority applied before a scheduler accepts delayed work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptRetryPolicy {
    /// Ordinary inference retains the existing deliberately unbounded policy.
    UnboundedInference,
    /// Compaction allows delayed transport bursts, but bounds other failures.
    FiveAttemptStandaloneCompaction,
}

/// Closed scheduling result after one provider attempt fails transiently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptRetryDisposition {
    /// Retain the logical work for another attempt.
    Retry,
    /// A pre-output transport burst exhausted its short retries; retain the
    /// work.
    TransportBackoff(Duration),
    /// The logical work terminalizes at this finite one-based attempt.
    Terminal(tau_proto::ProviderAttempt),
}

/// Attempts per transport burst, and total limit for other compaction failures.
pub const STANDALONE_COMPACTION_ATTEMPT_LIMIT: tau_proto::ProviderAttempt =
    match tau_proto::ProviderAttempt::new(5) {
        Some(attempt) => attempt,
        None => panic!("standalone compaction attempt limit must be nonzero"),
    };

impl PromptRetryPolicy {
    /// Selects retry authority from the immutable prompt operation.
    #[must_use]
    pub fn for_operation(operation: tau_proto::PromptOperation) -> Self {
        match operation {
            tau_proto::PromptOperation::Inference => Self::UnboundedInference,
            tau_proto::PromptOperation::StandaloneCompaction => {
                Self::FiveAttemptStandaloneCompaction
            }
        }
    }

    /// Returns the complete scheduling disposition after one more failure.
    ///
    /// Standalone work must stop at a terminal disposition; its next attempt
    /// must remain representable by `ProviderAttempt`.
    #[must_use]
    pub fn after_failure(
        self,
        previous_failures: u64,
        class: RetryClass,
    ) -> PromptRetryDisposition {
        if self == Self::UnboundedInference {
            return PromptRetryDisposition::Retry;
        }
        let failures = previous_failures
            .checked_add(1)
            .and_then(|attempt| u32::try_from(attempt).ok())
            .expect("standalone scheduler never dispatches an unrepresentable attempt");
        let attempt =
            tau_proto::ProviderAttempt::new(failures).expect("failure ordinal is nonzero");
        // The last wire identity closes this attempt; it cannot authorize a
        // successor or be reused by a saturated retry counter.
        if failures == u32::MAX {
            return PromptRetryDisposition::Terminal(attempt);
        }
        let failures = u64::from(failures);
        let limit = u64::from(STANDALONE_COMPACTION_ATTEMPT_LIMIT.get());
        match self {
            Self::UnboundedInference => PromptRetryDisposition::Retry,
            Self::FiveAttemptStandaloneCompaction if class == RetryClass::Transport => {
                if failures.is_multiple_of(limit) {
                    let burst = failures / limit;
                    // One, two, four, then five minutes between bounded bursts.
                    let seconds = 60_u64.saturating_mul(1 << (burst - 1).min(3)).min(300);
                    PromptRetryDisposition::TransportBackoff(Duration::from_secs(seconds))
                } else {
                    PromptRetryDisposition::Retry
                }
            }
            Self::FiveAttemptStandaloneCompaction if limit <= failures => {
                PromptRetryDisposition::Terminal(attempt)
            }
            Self::FiveAttemptStandaloneCompaction => PromptRetryDisposition::Retry,
        }
    }
}
