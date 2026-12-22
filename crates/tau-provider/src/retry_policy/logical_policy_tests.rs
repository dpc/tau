//! Operation budgets and cadence remain shared policy, not provider runtime
//! scheduling behavior.

use super::*;

/// A new transport burst restarts the cadence even with cumulative failures.
#[test]
fn generated_retry_delays_follow_fibonacci_within_each_burst() {
    for attempts in [0, 5] {
        let mut state = PromptRetryState {
            attempts,
            ..Default::default()
        };
        for seconds in [10, 10, 20, 30] {
            let delay = state.next_delay(RetryClass::Transport, "episode", Duration::from_secs(10));
            let base = Duration::from_secs(seconds);
            assert!((base..=base + base / 5).contains(&delay), "{delay:?}");
        }
    }
}

/// Sustained failures cap delay without exhausting ordinary inference retries.
#[test]
fn generated_retry_delay_caps_without_exhausting_attempts() {
    let mut state = PromptRetryState::default();
    for _ in 0..10_000 {
        let delay = state.next_delay(RetryClass::Unknown, "ap-persistent", Duration::from_secs(1));
        assert!(delay <= Duration::from_secs(30 * 60));
    }
    assert_eq!(state.attempts, 10_000);
}

/// Standalone nontransport failures exhaust their budget without bounding
/// inference.
#[test]
fn standalone_retry_budget_exhausts_without_bounding_inference() {
    let compaction =
        PromptRetryPolicy::for_operation(tau_proto::PromptOperation::StandaloneCompaction);
    assert_eq!(
        compaction,
        PromptRetryPolicy::FiveAttemptStandaloneCompaction
    );
    assert_eq!(
        compaction.after_failure(3, RetryClass::Auth),
        PromptRetryDisposition::Retry
    );
    assert_eq!(
        compaction.after_failure(4, RetryClass::Auth),
        PromptRetryDisposition::Terminal(STANDALONE_COMPACTION_ATTEMPT_LIMIT)
    );
    let inference = PromptRetryPolicy::for_operation(tau_proto::PromptOperation::Inference);
    assert_eq!(inference, PromptRetryPolicy::UnboundedInference);
    assert_eq!(
        inference.after_failure(u64::MAX, RetryClass::Auth),
        PromptRetryDisposition::Retry
    );
    for class in [
        RetryClass::Auth,
        RetryClass::Unknown,
        RetryClass::Overload,
        RetryClass::Throttle,
        RetryClass::UsageWindow,
        RetryClass::Account,
    ] {
        assert_eq!(
            compaction.after_failure(9, class),
            PromptRetryDisposition::Terminal(tau_proto::ProviderAttempt::new(10).expect("attempt"))
        );
    }
}

/// Transport retries reserve the final representable attempt for termination.
#[test]
fn standalone_retry_counter_endpoint_reserves_terminal_identity() {
    let policy = PromptRetryPolicy::FiveAttemptStandaloneCompaction;
    assert_eq!(
        policy.after_failure(u64::from(u32::MAX) - 2, RetryClass::Transport),
        PromptRetryDisposition::Retry
    );
    assert_eq!(
        policy.after_failure(u64::from(u32::MAX) - 1, RetryClass::Transport),
        PromptRetryDisposition::Terminal(
            tau_proto::ProviderAttempt::new(u32::MAX).expect("final finite attempt")
        )
    );
}
