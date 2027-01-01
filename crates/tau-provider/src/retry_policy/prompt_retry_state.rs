//! Deterministic retry cadence, independent of workers and scheduling
//! ownership.

use std::time::Duration;

use super::RetryClass;

/// Saturating Fibonacci state retained with logical work across attempts.
#[derive(Clone, Debug, Default)]
pub struct PromptRetryState {
    /// Number of failed provider attempts observed so far.
    pub attempts: u64,
    /// Previous Fibonacci value in milliseconds.
    pub previous: u64,
    /// Current Fibonacci value in milliseconds.
    pub current: u64,
}

impl PromptRetryState {
    /// Records one failure and returns its capped, deterministically jittered
    /// delay.
    ///
    /// The owner supplies the base interval so accelerated tests do not change
    /// the production cadence through this crate's compilation configuration.
    /// Keep `prompt_id` stable across the logical work's attempts.
    pub fn next_delay(
        &mut self,
        class: RetryClass,
        prompt_id: &str,
        base_delay: Duration,
    ) -> Duration {
        self.attempts = self.attempts.saturating_add(1);
        if class == RetryClass::IncompleteThinking {
            return Duration::ZERO;
        }
        let base_millis: u64 = base_delay.as_millis().try_into().unwrap_or(u64::MAX);
        let fibonacci = if self.current == 0 {
            self.previous = base_millis;
            self.current = base_millis;
            self.current
        } else {
            let next = self.previous.saturating_add(self.current);
            self.previous = self.current;
            self.current = next;
            self.previous
        };
        let ceiling: u64 = class
            .generated_delay_ceiling()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        let base_ceiling = ceiling.saturating_mul(5) / 6;
        let base = fibonacci.min(base_ceiling).max(base_millis);
        let jitter_range = (base / 5).max(1);
        let jitter = stable_retry_hash(prompt_id, self.attempts) % (jitter_range + 1);
        Duration::from_millis(base.saturating_add(jitter).min(ceiling))
    }
}

/// Stable, noncryptographic mixing for prompt-local retry and cooldown jitter.
///
/// This is scheduling input only, never credential or identity authority.
#[must_use]
pub fn stable_retry_hash(prompt_id: &str, attempt: u64) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ attempt;
    for byte in prompt_id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}
