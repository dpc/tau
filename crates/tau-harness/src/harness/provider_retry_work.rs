//! Process-local scheduling view of one committed retry obligation.

use super::*;

/// Saturates an unrepresentable remote delay at the latest representable
/// monotonic deadline instead of turning it into an early retry.
pub(super) fn retry_deadline(now: Instant, delay: Duration) -> Instant {
    if let Some(deadline) = now.checked_add(delay) {
        return deadline;
    }
    let mut low = 0_u128;
    let mut high = delay.as_nanos();
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let duration = Duration::new(
            u64::try_from(mid / 1_000_000_000).expect("bounded duration seconds"),
            (mid % 1_000_000_000) as u32,
        );
        if now.checked_add(duration).is_some() {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    now.checked_add(Duration::new(
        u64::try_from(low / 1_000_000_000).expect("bounded duration seconds"),
        (low % 1_000_000_000) as u32,
    ))
    .expect("representable deadline")
}

/// Content-free retry work reconstructed only from an accepted failure
/// boundary.
#[derive(Clone, Debug)]
pub(crate) struct ProviderRetryWork {
    /// A retry became actionable before this agent's turn floor opened.
    pub(super) waiting_for_turn_floor: bool,
    /// The due attempt must wait for semantic checkpoint capacity before
    /// preparing again.
    pub(super) waiting_for_capacity: bool,
    /// Exact canonical failure, including the reserved successor and cadence.
    pub(super) failed: tau_proto::ProviderAttemptFailed,
    /// Original ordinary checkpoint; standalone transactions keep their own
    /// cut.
    pub(super) checkpoint: Option<tau_proto::AgentInferenceDispatchStarted>,
    /// Prompt-time policy inputs survive live backoff, not process restart.
    pub(super) finish_policies: BTreeMap<String, tau_config::settings::CompactionPolicy>,
    /// Whether the failed prompt permitted a status trailer.
    pub(super) status_was_available: bool,
    /// Independent monotonic delay, excluding mutable profile cooldowns.
    pub(super) due: Instant,
    /// One explicit user claim bypassing delay without resetting episode
    /// budget.
    pub(super) manual_probe: bool,
    /// Ordinary cold replay must establish new connection-local private pins.
    pub(super) restore_profile: bool,
}
