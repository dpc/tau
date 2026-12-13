//! Rolling ledgers. Requests age from admission, tokens from settlement.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Limits {
    /// Explicit acknowledgment of the reset boundary.
    scope: String,
    /// Active reservations.
    pub concurrent_requests: u32,
    /// Client JSON bytes.
    pub max_request_bytes: usize,
    /// Ceiling across models.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Simultaneously applicable windows.
    rates: Vec<Rate>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rate {
    /// Integer duration with unit.
    window: String,
    /// Admission budget.
    requests: usize,
    /// Optional generation budget.
    output_tokens: Option<u64>,
}
fn duration(s: &str) -> Option<Duration> {
    let unit = match s.chars().last()? {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => return None,
    };
    let secs = s[..s.len() - 1].parse::<u64>().ok()?.checked_mul(unit)?;
    (1..=31 * 86400)
        .contains(&secs)
        .then(|| Duration::from_secs(secs))
}
impl Limits {
    pub(super) fn valid(&self, native: bool) -> bool {
        let bytes = if native { 16_000_000 } else { 4 * 1024 * 1024 };
        let tokens = match (native, self.max_output_tokens) {
            (true, None) => 0,
            (false, Some(n)) if 0 < n => u64::from(n),
            _ => return false,
        };
        self.scope == "provider_generation"
            && (1..=super::MAX_CONCURRENT_REQUESTS as u32).contains(&self.concurrent_requests)
            && (1..=bytes).contains(&self.max_request_bytes)
            && (1..=8).contains(&self.rates.len())
            && self.rates.iter().all(|r| {
                duration(&r.window).is_some()
                    && (1..=100_000).contains(&r.requests)
                    && r.output_tokens.is_none_or(|t| !native && tokens <= t)
            })
    }
}
#[derive(Default)]
struct Ledger {
    /// Admission expirations.
    requests: VecDeque<Instant>,
    /// Output expirations and charges.
    outputs: VecDeque<(Instant, u64)>,
    /// Running total of outputs.
    spent: u64,
}
impl Ledger {
    fn expire(&mut self, now: Instant) {
        while self.requests.front().is_some_and(|t| *t <= now) {
            self.requests.pop_front();
        }
        while let Some((_, tokens)) = self.outputs.pop_front_if(|(t, _)| *t <= now) {
            self.spent -= tokens;
        }
    }
    fn wait(&self, now: Instant, rate: &Rate, reserved: u64, max: u64) -> u64 {
        let mut wait = 0;
        if self.requests.len() >= rate.requests {
            wait = seconds(self.requests[0] - now);
        }
        if let Some(limit) = rate.output_tokens {
            let mut needed = (self.spent + reserved + max).saturating_sub(limit);
            if 0 < needed {
                for (expiry, amount) in &self.outputs {
                    needed = needed.saturating_sub(*amount);
                    if needed == 0 {
                        return wait.max(seconds(*expiry - now));
                    }
                }
                // Pending work has no known settlement; poll after a second.
                wait = wait.max(1);
            }
        }
        wait
    }
}
fn seconds(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() != 0)
}

pub(super) struct Budget {
    /// Immutable operator policy.
    pub limits: Limits,
    /// Each ledger has at most requests + concurrency outstanding charges.
    windows: Vec<Ledger>,
    /// In-flight maximums never expire.
    reserved: u64,
}
impl Budget {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            windows: limits.rates.iter().map(|_| Ledger::default()).collect(),
            limits,
            reserved: 0,
        }
    }
    pub(super) fn reserve(&mut self, now: Instant, active: u32, max: u64) -> Result<(), u64> {
        let mut retry = u64::from(active >= self.limits.concurrent_requests);
        for (ledger, rate) in self.windows.iter_mut().zip(&self.limits.rates) {
            ledger.expire(now);
            retry = retry.max(ledger.wait(now, rate, self.reserved, max));
        }
        if 0 < retry {
            return Err(retry);
        }
        for (ledger, rate) in self.windows.iter_mut().zip(&self.limits.rates) {
            ledger
                .requests
                .push_back(now + duration(&rate.window).expect("validated"));
        }
        self.reserved += max;
        Ok(())
    }
    pub(super) fn settle(&mut self, now: Instant, max: u64, charge: u64) {
        self.reserved -= max;
        for (ledger, rate) in self.windows.iter_mut().zip(&self.limits.rates) {
            if rate.output_tokens.is_some() {
                ledger.expire(now);
                ledger.spent += charge;
                ledger
                    .outputs
                    .push_back((now + duration(&rate.window).expect("validated"), charge));
            }
        }
    }
    pub(super) fn report(&mut self, now: Instant, active: u32, generation: &str) -> Value {
        let windows:Vec<_>=self.windows.iter_mut().zip(&self.limits.rates).map(|(ledger,r)|{
            ledger.expire(now);
            json!({"window":r.window,"remaining_requests":r.requests-ledger.requests.len(),"remaining_output_tokens":r.output_tokens.map(|limit|limit.saturating_sub(ledger.spent+self.reserved)),"retry_after_seconds":ledger.wait(now,r,self.reserved,u64::from(self.limits.max_output_tokens.unwrap_or_default()))})
        }).collect();
        json!({"generation":generation,"limits":self.limits,"in_flight":active,"available_concurrency":self.limits.concurrent_requests-active,"reserved_output_tokens":self.reserved,"windows":windows})
    }
}
