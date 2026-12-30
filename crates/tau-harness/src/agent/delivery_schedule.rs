//! Runtime-only immutable notification delivery deadlines.

use std::time::{Duration, Instant};

use tau_config::settings::NotificationDeliveryPolicy;

#[cfg(test)]
mod tests;

/// Runtime state selecting one deadline from an admitted delivery schedule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeliveryDeadlineKind {
    /// Target is dispatchable and idle.
    Idle,
    /// Idle with no owned work that queued UI input could interrupt.
    QuiescentIdle,
    /// Idle with a self-reported waiting status and no owned work.
    QuiescentWaiting,
    /// Target waits for any input or self-reports `Waiting`.
    WaitAny,
    /// Sole input-only wait with no other owned work.
    QuiescentWaitAny,
    /// Target waits for one or more exact tool calls.
    WaitTool,
    /// Target is busy with work that notification delivery cannot preempt.
    Unavailable,
}

/// Whether an occurrence uses deadlines, only accompanies work, or waits for
/// the absence of work it could interrupt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeliveryActivation {
    /// Existing immutable deadlines with sticky readiness.
    Scheduled,
    /// Manual activation must be inspected even during owned work.
    Flushed,
    /// Context that cannot independently activate an agent.
    PullOnly,
    /// Recheck current ownership at every scheduling cut.
    WhenQuiescent,
}

/// One occurrence's activation advice and scheduling hints. Timed advice has
/// sticky readiness; queued input always rechecks current ownership.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeliverySchedule {
    /// Select timed, pull-only, or current-quiescence activation.
    activation: DeliveryActivation,
    /// Deadline selected while the target is idle.
    idle_deadline: Instant,
    /// Deadline selected for input, bare, or self-reported waiting.
    wait_any_deadline: Instant,
    /// Deadline selected for exact tool waiting.
    wait_tool_deadline: Instant,
    /// Whether a deadline elapsed or the first quiescent scheduling hint ran.
    ready: bool,
    /// Whether the initial readiness hint was applied on the owning branch.
    /// Queue input-wait activation remains level-triggered independently.
    activation_applied: bool,
}

impl DeliverySchedule {
    /// Whether this occurrence may only accompany independently authorized
    /// work.
    pub(crate) fn is_pull_only(&self) -> bool {
        self.activation == DeliveryActivation::PullOnly
    }

    /// Anchor all default-policy deadlines to one immutable monotonic cut.
    pub(crate) fn new(
        admitted_at: Instant,
        policy: NotificationDeliveryPolicy,
    ) -> Result<Self, String> {
        Ok(Self {
            activation: DeliveryActivation::Scheduled,
            idle_deadline: admitted_at.checked_add(policy.idle()).ok_or_else(|| {
                "notification idle delay exceeds the monotonic clock range".to_owned()
            })?,
            wait_any_deadline: admitted_at.checked_add(policy.wait_any()).ok_or_else(|| {
                "notification wait-any delay exceeds the monotonic clock range".to_owned()
            })?,
            wait_tool_deadline: admitted_at.checked_add(policy.wait_tool()).ok_or_else(|| {
                "notification wait-tool delay exceeds the monotonic clock range".to_owned()
            })?,
            ready: false,
            activation_applied: false,
        })
    }

    /// Resolve source advice before applying defaults or doing clock
    /// arithmetic.
    ///
    /// The MAX sentinel must not be clamped into an activating finite delay.
    pub(crate) fn advised(
        received_at: Instant,
        advice: Option<Duration>,
        policy: NotificationDeliveryPolicy,
    ) -> Result<Option<Self>, String> {
        match advice {
            Some(Duration::MAX) => Ok(Some(Self::passive(received_at))),
            Some(delay) => {
                let deadline = received_at.checked_add(delay).ok_or_else(|| {
                    "source delivery delay exceeds the monotonic clock range".to_owned()
                })?;
                Ok(Some(Self {
                    activation: DeliveryActivation::Scheduled,
                    idle_deadline: deadline,
                    wait_any_deadline: deadline,
                    wait_tool_deadline: deadline,
                    ready: false,
                    activation_applied: false,
                }))
            }
            None if policy.is_immediate() => Ok(None),
            None => Self::new(received_at, policy).map(Some),
        }
    }

    /// Keep context eligible for coalescing without an independent deadline.
    pub(crate) fn passive(now: Instant) -> Self {
        Self {
            activation: DeliveryActivation::PullOnly,
            idle_deadline: now,
            wait_any_deadline: now,
            wait_tool_deadline: now,
            ready: false,
            activation_applied: false,
        }
    }

    /// Keep the flush cut on the scheduler until a bounded cohort inspects
    /// this occurrence. Inspection makes readiness sticky even if the wake
    /// is then excluded, so branch changes or suppression cannot cause spin.
    pub(crate) fn flush_at(schedule: &mut Option<Self>, now: Instant) {
        if schedule.as_ref().is_some_and(|current| {
            current.activation == DeliveryActivation::Flushed && !current.ready
        }) {
            // Another flush before inspection cannot move the first cut
            // past an intervening wait timeout.
            return;
        }
        *schedule = Some(Self {
            activation: DeliveryActivation::Flushed,
            idle_deadline: now,
            wait_any_deadline: now,
            wait_tool_deadline: now,
            ready: false,
            activation_applied: false,
        });
    }

    /// Construct a cold-replay obligation that is immediately trigger-ready.
    pub(crate) fn replay_ready(now: Instant) -> Self {
        Self {
            activation: DeliveryActivation::Scheduled,
            idle_deadline: now,
            wait_any_deadline: now,
            wait_tool_deadline: now,
            ready: true,
            activation_applied: false,
        }
    }

    /// Queue visible input without granting permission to interrupt owned work.
    pub(crate) fn when_quiescent(now: Instant) -> Self {
        Self {
            activation: DeliveryActivation::WhenQuiescent,
            idle_deadline: now,
            wait_any_deadline: now,
            wait_tool_deadline: now,
            ready: false,
            activation_applied: false,
        }
    }

    /// Return whether the selected deadline is already due without mutating
    /// state.
    pub(crate) fn is_ready_at(&self, kind: DeliveryDeadlineKind, now: Instant) -> bool {
        if self.activation == DeliveryActivation::WhenQuiescent {
            return matches!(
                kind,
                DeliveryDeadlineKind::QuiescentIdle
                    | DeliveryDeadlineKind::QuiescentWaiting
                    | DeliveryDeadlineKind::QuiescentWaitAny
            );
        }
        !self.is_pull_only()
            && (self.ready || self.deadline(kind).is_some_and(|deadline| deadline <= now))
    }

    /// Return the currently applicable immutable deadline.
    pub(crate) fn deadline(&self, kind: DeliveryDeadlineKind) -> Option<Instant> {
        if self.activation == DeliveryActivation::WhenQuiescent {
            return ((!self.activation_applied || kind == DeliveryDeadlineKind::QuiescentWaitAny)
                && self.is_ready_at(kind, self.idle_deadline))
            .then_some(self.idle_deadline);
        }
        if self.is_pull_only() || self.ready {
            return None;
        }
        if self.activation == DeliveryActivation::Flushed {
            return Some(self.idle_deadline);
        }
        match kind {
            DeliveryDeadlineKind::Idle | DeliveryDeadlineKind::QuiescentIdle => {
                Some(self.idle_deadline)
            }
            DeliveryDeadlineKind::WaitAny
            | DeliveryDeadlineKind::QuiescentWaiting
            | DeliveryDeadlineKind::QuiescentWaitAny => Some(self.wait_any_deadline),
            DeliveryDeadlineKind::WaitTool => Some(self.wait_tool_deadline),
            DeliveryDeadlineKind::Unavailable => None,
        }
    }

    /// Make the schedule permanently ready when its selected deadline is due.
    pub(crate) fn mark_ready_at(&mut self, kind: DeliveryDeadlineKind, now: Instant) -> bool {
        if self.ready || self.deadline(kind).is_none_or(|deadline| now < deadline) {
            return false;
        }
        self.ready = true;
        true
    }

    /// Claim a deadline hint once, or wake a currently eligible input waiter.
    pub(crate) fn take_ready_activation(&mut self, kind: DeliveryDeadlineKind) -> bool {
        // An eligible input waiter may have been installed after an earlier
        // idle cut. Removing that waiter owns the one-shot side effect; an
        // earlier scheduling hint must not suppress it.
        if self.activation == DeliveryActivation::WhenQuiescent
            && kind == DeliveryDeadlineKind::QuiescentWaitAny
        {
            return true;
        }
        if !self.ready || self.activation_applied {
            return false;
        }
        self.activation_applied = true;
        true
    }
}
