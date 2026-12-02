//! Operator-configured schedules for the ordinary agent timer list.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::timer_cron::TimerCron;

/// Maximum number of simultaneous reminders for one agent.
pub const MAX_TIMERS_PER_AGENT: usize = 32;
/// Longest accepted reminder text, in bytes.
pub const MAX_TIMER_MESSAGE_BYTES: usize = 4096;
/// Longest path-safe timer identifier, in bytes.
pub const MAX_TIMER_ID_BYTES: usize = 64;
/// Minimum initial relative delay.
pub const MIN_TIMER_DELAY_SECONDS: u64 = 10;
/// Minimum fixed recurrence interval.
pub const MIN_TIMER_INTERVAL_SECONDS: u64 = 60;
/// Maximum initial delay or fixed interval.
pub const MAX_TIMER_DELAY_SECONDS: u64 = 10 * 365 * 24 * 60 * 60;

/// One configured timer, keyed by its ordinary agent timer ID.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimerPreset {
    /// Reminder text delivered to the agent.
    pub message: String,
    /// Initial delay, required for relative schedules.
    pub delay_seconds: Option<u64>,
    /// Optional fixed interval following an initial delay.
    pub interval_seconds: Option<u64>,
    /// Civil time in exact 24-hour `HH:MM` format.
    pub daily_time: Option<String>,
    /// Five-field crontab expression.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// Optional civil weekday restricting a clock schedule.
    pub weekday: Option<TimerWeekday>,
    /// Interpret the civil time as UTC; omission means host-local.
    pub utc: Option<bool>,
    /// Apply on the first session binding.
    #[serde(default = "yes")]
    pub on_start: bool,
    /// Apply on a genuine session resume, not a peer reconnect.
    #[serde(default = "yes")]
    pub on_resume: bool,
    /// Replace a colliding active ordinary timer rather than preserving it.
    #[serde(default = "yes")]
    pub replace: bool,
    /// For clock schedules, deliver one reminder for a known missed occurrence.
    /// Omission enables catch-up.
    pub fire_if_missed: Option<bool>,
}

/// A day of the civil week in the schedule's selected timezone.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimerWeekday {
    /// Monday.
    Monday,
    /// Tuesday.
    Tuesday,
    /// Wednesday.
    Wednesday,
    /// Thursday.
    Thursday,
    /// Friday.
    Friday,
    /// Saturday.
    Saturday,
    /// Sunday.
    Sunday,
}

impl TimerWeekday {
    /// Return the weekday spelling shared with the timer tool.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Monday => "monday",
            Self::Tuesday => "tuesday",
            Self::Wednesday => "wednesday",
            Self::Thursday => "thursday",
            Self::Friday => "friday",
            Self::Saturday => "saturday",
            Self::Sunday => "sunday",
        }
    }
}

const fn yes() -> bool {
    true
}

/// One ordinary timer-list mutation batch at a genuine session boundary.
/// Entries are selected at that boundary; later config edits do not reinterpret
/// it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentTimerPresetsApplied {
    /// Immutable session that contributed these timers.
    pub session_id: crate::SessionId,
    /// Canonical main bound to the session.
    pub agent_id: crate::AgentId,
    /// Wall clock at session start/resume, not at subscription or replay.
    pub started_at: crate::UnixMicros,
    /// Prior observed clean end of this session, if known and before resume.
    pub previous_end: Option<crate::UnixMicros>,
    /// Ordered presets enabled at this boundary.
    pub timers: BTreeMap<String, TimerPreset>,
}

/// Live-only notification that a failed installation will not replace any
/// timers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentTimerPresetsAbandoned {
    /// Session whose pending installation failed.
    pub session_id: crate::SessionId,
    /// Main agent whose ordinary timers may now fire.
    pub agent_id: crate::AgentId,
}

/// Validate a preset map without exposing reminder text in diagnostics.
pub fn validate_timer_presets(presets: &BTreeMap<String, TimerPreset>) -> Result<(), String> {
    if presets.len() > MAX_TIMERS_PER_AGENT {
        return Err(format!(
            "timers may contain at most {MAX_TIMERS_PER_AGENT} entries"
        ));
    }
    for (id, preset) in presets {
        validate_timer_id(id)?;
        preset
            .validate()
            .map_err(|error| format!("timers.{id}: {error}"))?;
    }
    Ok(())
}

/// Validate the path-safe timer identifiers accepted by configuration and
/// tools.
pub fn validate_timer_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_TIMER_ID_BYTES {
        return Err(format!("timer_id must be 1..={MAX_TIMER_ID_BYTES} bytes"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("timer_id must contain only ASCII letters, digits, '_' or '-'".to_owned());
    }
    Ok(())
}

impl TimerPreset {
    fn validate(&self) -> Result<(), String> {
        if self.message.is_empty() || self.message.len() > MAX_TIMER_MESSAGE_BYTES {
            return Err(format!(
                "message must be 1..={MAX_TIMER_MESSAGE_BYTES} bytes"
            ));
        }
        if self.daily_time.is_some() || self.cron.is_some() {
            if self.delay_seconds.is_some() || self.interval_seconds.is_some() {
                let mode = if self.cron.is_some() {
                    "cron"
                } else {
                    "daily_time"
                };
                return Err(format!(
                    "{mode} cannot be combined with a relative schedule"
                ));
            }
            if let Some(cron) = &self.cron {
                if self.daily_time.is_some() || self.weekday.is_some() {
                    return Err("cron cannot be combined with daily_time or weekday".to_owned());
                }
                TimerCron::parse(cron)?;
            } else if let Some(time) = &self.daily_time {
                parse_timer_clock_time(time)?;
            }
        } else {
            if self.weekday.is_some() {
                return Err("weekday requires daily_time".to_owned());
            }
            if self.utc.is_some() || self.fire_if_missed.is_some() {
                return Err("utc and fire_if_missed require daily_time or cron".to_owned());
            }
            if !self
                .delay_seconds
                .is_some_and(|s| (MIN_TIMER_DELAY_SECONDS..=MAX_TIMER_DELAY_SECONDS).contains(&s))
            {
                return Err(format!(
                    "delay_seconds must be {MIN_TIMER_DELAY_SECONDS}..={MAX_TIMER_DELAY_SECONDS}"
                ));
            }
            if self.interval_seconds.is_some_and(|s| {
                !(MIN_TIMER_INTERVAL_SECONDS..=MAX_TIMER_DELAY_SECONDS).contains(&s)
            }) {
                return Err(format!(
                    "interval_seconds must be {MIN_TIMER_INTERVAL_SECONDS}..={MAX_TIMER_DELAY_SECONDS}"
                ));
            }
        }
        Ok(())
    }
}

/// Parse exactly two decimal hour and minute digits with a colon separator.
pub fn parse_timer_clock_time(time: &str) -> Result<(u8, u8), String> {
    let [a, b, b':', c, d] = *time.as_bytes() else {
        return Err("daily_time must use exact HH:MM format".to_owned());
    };
    if ![a, b, c, d].iter().all(u8::is_ascii_digit) {
        return Err("daily_time must use exact HH:MM format".to_owned());
    }
    let hour = 10 * (a - b'0') + (b - b'0');
    let minute = 10 * (c - b'0') + (d - b'0');
    if 23 < hour || 59 < minute {
        return Err("daily_time must be 00:00..23:59".to_owned());
    }
    Ok((hour, minute))
}
