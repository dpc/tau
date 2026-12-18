use jiff::Timestamp;
use jiff::tz::{TimeZone, TimeZoneTransition};
use tau_proto::UnixMicros;

use crate::{CronSchedule, DailySchedule};

/// A calendar recurrence sharing the timer's wall-clock runtime and replay
/// path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WallClockSchedule {
    /// One local time per day, optionally restricted to a weekday.
    Daily(DailySchedule),
    /// Five-field crontab expression.
    Cron(CronSchedule),
}

impl WallClockSchedule {
    /// Return whether this schedule uses UTC instead of the host timezone.
    pub(crate) fn is_utc(&self) -> bool {
        match self {
            Self::Daily(schedule) => schedule.is_utc(),
            Self::Cron(schedule) => schedule.is_utc(),
        }
    }

    /// Render the recurrence without the separately displayed timezone.
    pub(crate) fn display_recurrence(&self) -> String {
        match self {
            Self::Daily(schedule) => schedule.display_recurrence(),
            Self::Cron(schedule) => schedule.display_recurrence(),
        }
    }

    /// Find the first valid occurrence strictly after `after`.
    pub(crate) fn next_after(
        &self,
        after: UnixMicros,
        local_timezone: Option<&TimeZone>,
    ) -> Result<UnixMicros, String> {
        match self {
            Self::Daily(schedule) => schedule.next_after(after, local_timezone),
            Self::Cron(schedule) => schedule.next_after(after, local_timezone),
        }
    }

    /// Count overdue occurrences and return the first occurrence after `now`.
    pub(crate) fn advance_past(
        &self,
        first: UnixMicros,
        now: UnixMicros,
        local_timezone: Option<&TimeZone>,
    ) -> Result<(UnixMicros, u64), String> {
        match self {
            Self::Daily(schedule) => schedule.advance_past(first, now, local_timezone),
            Self::Cron(schedule) => schedule.advance_past(first, now, local_timezone),
        }
    }
}

/// Iterate over the transitions after `first` through `next`, inclusive at
/// the upper bound because a jump at the next occurrence can skip earlier days.
pub(crate) fn transitions_between(
    timezone: &TimeZone,
    first: Timestamp,
    next: Timestamp,
) -> impl Iterator<Item = TimeZoneTransition<'_>> {
    let mut previous = first;
    timezone.following(first).take_while(move |transition| {
        let current = transition.timestamp();
        // Jiff can repeat the last transition of a TZif without a POSIX tail.
        let advanced = previous < current;
        previous = current;
        advanced && current <= next
    })
}
