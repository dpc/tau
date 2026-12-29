//! Last-observed quota for each provider, independent of model pacing.

use std::cmp::Reverse;
use std::fmt::Write as _;

use jiff::Timestamp;
use tau_proto::{ProviderQuotaWindow, QuotaWindowSeconds, UnixMillis};

use super::{QuotaPacingState, SOFT_STALE, age, is_weekly, trusted_remaining_ms};

impl QuotaPacingState {
    /// Formats the current snapshots without inferring model applicability.
    pub(crate) fn usage_report(&self, now: UnixMillis) -> String {
        if self.current.is_empty() {
            return "No provider quota observations yet.".into();
        }

        let mut providers: Vec<_> = self.current.iter().collect();
        providers.sort_unstable_by_key(|(provider, _)| *provider);
        let mut report = String::from("Provider quota observations:");
        for (provider, current) in providers {
            let _ = write!(report, "\n{provider}:");
            if current.windows.is_empty() {
                report.push_str(" no quota windows available");
            }
            let mut windows: Vec<_> = current.windows.iter().collect();
            windows
                .sort_unstable_by_key(|window| (Reverse(window.window_seconds.get()), &window.key));
            for window in windows {
                format_window(&mut report, window, now);
            }
        }
        report
    }
}

fn format_window(report: &mut String, window: &ProviderQuotaWindow, now: UnixMillis) {
    let percent = format!(
        "{:.2}",
        f64::from(10_000 - window.used_basis_points) / 100.0
    );
    let percent = percent.trim_end_matches('0').trim_end_matches('.');
    let _ = write!(
        report,
        "\n  {}: {percent}% left",
        window_label(window.window_seconds),
    );

    let last_known = match trusted_reset(window, now) {
        Some((reset, remaining)) => {
            let utc = reset.strftime("%Y-%m-%dT%H:%MZ");
            if 0 < remaining {
                let _ = write!(report, "  resets {utc} ({})", remaining_label(remaining));
                false
            } else {
                let _ = write!(report, "  reset passed {utc}");
                true
            }
        }
        None => {
            if let Some(reset) = reported_reset(window) {
                let _ = write!(
                    report,
                    "  reported reset {}",
                    reset.strftime("%Y-%m-%dT%H:%MZ")
                );
                true
            } else {
                report.push_str("  reset unknown");
                false
            }
        }
    };
    if last_known || age(window.usage_observed_at_unix_ms, now).is_none_or(|age| SOFT_STALE < age) {
        report.push_str("  last known");
    }
}

/// Projects trustworthy timing onto the UI's UTC clock, with signed time left.
fn trusted_reset(window: &ProviderQuotaWindow, now: UnixMillis) -> Option<(Timestamp, i128)> {
    let remaining = trusted_remaining_ms(window, now)?;
    let millis = i64::try_from(i128::from(now.get()) + remaining).ok()?;
    Some((Timestamp::from_millisecond(millis).ok()?, remaining))
}

/// Shows nonzero days, hours, and minutes without rounding upward.
fn remaining_label(milliseconds: i128) -> String {
    let minutes = milliseconds / 60_000;
    if minutes == 0 {
        return "<1m".into();
    }

    let mut label = String::new();
    for (count, unit) in [
        (minutes / 1_440, 'd'),
        (minutes / 60 % 24, 'h'),
        (minutes % 60, 'm'),
    ] {
        if count == 0 {
            continue;
        }
        if !label.is_empty() {
            label.push(' ');
        }
        let _ = write!(label, "{count}{unit}");
    }
    label
}

/// Uses a provider-reported calendar time, or derives one from a relative
/// anchor.
fn reported_reset(window: &ProviderQuotaWindow) -> Option<Timestamp> {
    window
        .reset_at_unix_seconds
        .and_then(|reset| Timestamp::from_second(reset.get().try_into().ok()?).ok())
        .or_else(|| {
            let anchor = window.timing_anchor_observed_at_unix_ms?.get();
            let remaining = window.remaining_seconds_at_timing_anchor?.get();
            let millis = i128::from(anchor) + i128::from(remaining) * 1_000;
            Timestamp::from_millisecond(millis.try_into().ok()?).ok()
        })
}

fn window_label(seconds: QuotaWindowSeconds) -> String {
    let duration = seconds.get();
    match duration {
        _ if is_weekly(seconds) => "weekly".into(),
        86_400 => "daily".into(),
        _ if duration.is_multiple_of(86_400) => format!("{}d", duration / 86_400),
        _ if duration.is_multiple_of(3_600) => format!("{}h", duration / 3_600),
        _ if duration.is_multiple_of(60) => format!("{}m", duration / 60),
        _ => format!("{duration}s"),
    }
}
