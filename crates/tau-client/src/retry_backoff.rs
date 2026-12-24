use std::time::{Duration, Instant};

/// Bounded backoff for transient tool contention, shared across one invocation.
///
/// Retry only operations known to be safe to repeat (e.g. a correlated Blob
/// Busy reply). The owner must preserve cancellation, correlation and any
/// existing deadline. Park the operation rather than sleeping on a runtime
/// loop.
#[derive(Default)]
pub struct RetryBackoff {
    /// Number of delays consumed, including any pending retry.
    used: usize,
    /// Wake time while parked, with no request outstanding.
    at: Option<Instant>,
}

impl RetryBackoff {
    /// Consume one delay for callers managing their own waits (1,575 ms total).
    pub fn next_delay(&mut self) -> Option<Duration> {
        let ms = *[25, 50, 100, 200, 400, 800].get(self.used)?;
        self.used += 1;
        Some(Duration::from_millis(ms))
    }

    /// Park until the next delay elapses, returning false on exhaustion.
    pub fn schedule(&mut self, now: Instant) -> bool {
        let Some(delay) = self.next_delay() else {
            return false;
        };
        self.at = Some(now + delay);
        true
    }

    /// Return the next retry wakeup, if parked.
    pub fn deadline(&self) -> Option<Instant> {
        self.at
    }

    /// Claim the parked operation once its delay has elapsed.
    pub fn take_due(&mut self, now: Instant) -> bool {
        self.at.take_if(|at| *at <= now).is_some()
    }
}
