//! Shared deadline defaults and syntax for `tau exec` and `tau message
//! --wait-response`.

use std::time::{Duration, Instant};

/// Default caller deadline for both one-shot response commands.
pub(crate) const DEFAULT_RESPONSE_TIMEOUT: &str = "15m";

/// Parse a positive duration with a unit suffix, or a bare count of seconds.
pub(crate) fn parse_timeout(arg: &str) -> Result<Duration, &'static str> {
    let (amount, multiplier) = if let Some(amount) = arg.strip_suffix("ms") {
        (amount, 1)
    } else if let Some(amount) = arg.strip_suffix('s') {
        (amount, 1_000)
    } else if let Some(amount) = arg.strip_suffix('m') {
        (amount, 60_000)
    } else if let Some(amount) = arg.strip_suffix('h') {
        (amount, 3_600_000)
    } else {
        (arg, 1_000)
    };
    amount
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(multiplier))
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .filter(|duration| Instant::now().checked_add(*duration).is_some())
        .ok_or("expected a positive duration in ms, s, m, or h (bare numbers are seconds)")
}
