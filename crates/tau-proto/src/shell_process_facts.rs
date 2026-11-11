use serde::{Deserialize, Serialize};

use crate::ShellTerminationReason;

/// Producer-observed process termination, independent of tool invocation
/// outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "WireFacts")]
pub struct ShellProcessFacts {
    /// Operational reason the process stopped.
    reason: ShellTerminationReason,
    /// Observed exit code, if the platform reported one.
    exit_code: Option<i32>,
    /// Observed terminating signal, if the platform reported one.
    signal: Option<i32>,
}

/// Unvalidated wire representation; constructors and decoding share validation.
#[derive(Deserialize)]
struct WireFacts {
    /// Operational termination classification.
    reason: ShellTerminationReason,
    /// Observed exit code.
    exit_code: Option<i32>,
    /// Observed terminating signal.
    signal: Option<i32>,
}

impl TryFrom<WireFacts> for ShellProcessFacts {
    type Error = &'static str;

    fn try_from(value: WireFacts) -> Result<Self, Self::Error> {
        Self::new(value.reason, value.exit_code, value.signal)
    }
}

impl ShellProcessFacts {
    /// Validate observations without assigning a tool result or error source.
    pub fn new(
        reason: ShellTerminationReason,
        exit_code: Option<i32>,
        signal: Option<i32>,
    ) -> Result<Self, &'static str> {
        if signal.is_some_and(|signal| signal <= 0) {
            return Err("a terminating signal must be positive");
        }
        match reason {
            ShellTerminationReason::Exit if exit_code.is_none() || signal.is_some() => {
                return Err("normal exit requires an exit code and no signal");
            }
            ShellTerminationReason::Signal if signal.is_none() => {
                return Err("signal termination requires a signal");
            }
            ShellTerminationReason::StartError if exit_code.is_some() || signal.is_some() => {
                return Err("a process that did not start has no exit observations");
            }
            _ => {}
        }
        Ok(Self {
            reason,
            exit_code,
            signal,
        })
    }

    /// Record a normal process exit, including nonzero command exits.
    #[must_use]
    pub fn exited(code: i32) -> Self {
        Self {
            reason: ShellTerminationReason::Exit,
            exit_code: Some(code),
            signal: None,
        }
    }

    /// Record termination by a platform signal.
    pub fn signaled(signal: i32) -> Result<Self, &'static str> {
        Self::new(ShellTerminationReason::Signal, None, Some(signal))
    }

    /// Record a deadline and any subsequent platform exit observation.
    pub fn timed_out(code: Option<i32>, signal: Option<i32>) -> Result<Self, &'static str> {
        Self::new(ShellTerminationReason::Timeout, code, signal)
    }

    /// Record cancellation and any subsequent platform exit observation.
    pub fn canceled(code: Option<i32>, signal: Option<i32>) -> Result<Self, &'static str> {
        Self::new(ShellTerminationReason::Canceled, code, signal)
    }

    /// Record a failure before a process started.
    #[must_use]
    pub fn start_error() -> Self {
        Self {
            reason: ShellTerminationReason::StartError,
            exit_code: None,
            signal: None,
        }
    }

    /// Record an unclassified stop without inventing an exit observation.
    #[must_use]
    pub fn unknown() -> Self {
        Self {
            reason: ShellTerminationReason::Unknown,
            exit_code: None,
            signal: None,
        }
    }

    /// Return the operational termination classification.
    #[must_use]
    pub const fn reason(self) -> ShellTerminationReason {
        self.reason
    }

    /// Return an observed normal exit code.
    #[must_use]
    pub const fn exit_code(self) -> Option<i32> {
        self.exit_code
    }

    /// Return an observed terminating signal.
    #[must_use]
    pub const fn signal(self) -> Option<i32> {
        self.signal
    }

    /// True only for a normal zero exit, not merely a successful tool
    /// invocation.
    #[must_use]
    pub const fn success(self) -> bool {
        matches!(self.reason, ShellTerminationReason::Exit) && matches!(self.exit_code, Some(0))
    }
}
