//! Structured shell outcomes projected from canonical terminal CBOR.

pub(super) use tau_proto::ShellProcessOutcome as ShellOutcome;
#[cfg(test)]
use tau_proto::{CborValue, ShellProcessOutcomeSource as ShellOutcomeSource};
use tau_proto::{Event, ShellTerminationReason};

/// Project process outcomes without counting canceled processes as failures.
pub(super) fn project(event: &Event) -> Option<ShellOutcome> {
    ShellOutcome::from_terminal_event(event)
        .filter(|outcome| outcome.termination_reason() != ShellTerminationReason::Canceled)
}

#[cfg(test)]
mod tests;
