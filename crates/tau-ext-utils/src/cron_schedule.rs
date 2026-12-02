use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::{AmbiguousOffset, TimeZone};
use tau_proto::UnixMicros;
use tau_proto::timer_cron::TimerCron;

use crate::daily_schedule::{WallClockZone, timestamp, unix_micros};

/// A crontab expression interpreted in UTC or the current host timezone.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CronSchedule {
    /// Validated calendar and time fields.
    cron: TimerCron,
    /// Clock authority used to interpret matching civil minutes.
    zone: WallClockZone,
}

impl CronSchedule {
    /// Parse a five-field crontab expression in the selected clock authority.
    pub(crate) fn parse(expression: &str, zone: WallClockZone) -> Result<Self, String> {
        Ok(Self {
            cron: TimerCron::parse(expression)?,
            zone,
        })
    }

    /// Return whether this schedule uses UTC.
    pub(crate) fn is_utc(&self) -> bool {
        self.zone == WallClockZone::Utc
    }

    /// Render the expression without the separately displayed timezone.
    pub(crate) fn display_recurrence(&self) -> String {
        format!("cron '{}'", self.cron.expression())
    }

    /// Find the first valid occurrence strictly after `after`.
    pub(crate) fn next_after(
        &self,
        after: UnixMicros,
        local_timezone: Option<&TimeZone>,
    ) -> Result<UnixMicros, String> {
        unix_micros(self.next_timestamp(timestamp(after)?, self.zone.timezone(local_timezone)?)?)
    }

    /// Honor the stored first deadline and count subsequent overdue matches.
    pub(crate) fn advance_past(
        &self,
        first: UnixMicros,
        now: UnixMicros,
        local_timezone: Option<&TimeZone>,
    ) -> Result<(UnixMicros, u64), String> {
        let timezone = self.zone.timezone(local_timezone)?;
        let subsequent = self.next_timestamp(timestamp(first)?, timezone)?;
        let now = timestamp(now)?;
        if now < subsequent {
            return Ok((unix_micros(subsequent)?, 1));
        }
        let next = self.next_timestamp(now, timezone)?;
        let start = timezone.to_datetime(subsequent);
        let end = timezone.to_datetime(next);
        let mut count = self.count_civil(start, end)?;
        let mut before = timezone.to_offset(subsequent);
        for transition in timezone.following(subsequent) {
            // A forward jump can remove matches immediately before `next`,
            // even if `next` is the instant of the transition itself.
            if next < transition.timestamp() {
                break;
            }
            let after = transition.offset();
            let gap_start = before.to_datetime(transition.timestamp()).max(start);
            let gap_end = after.to_datetime(transition.timestamp()).min(end);
            if gap_start < gap_end {
                count -= self.count_civil(gap_start, gap_end)?;
            }
            before = after;
        }
        Ok((unix_micros(next)?, count + 1))
    }

    fn next_timestamp(&self, after: Timestamp, timezone: &TimeZone) -> Result<Timestamp, String> {
        let start = timezone.to_datetime(after);
        let mut date = start.date();
        loop {
            if self.cron.matches_date(date) {
                for time in self.cron.times() {
                    let candidate = DateTime::from_parts(date, time);
                    if candidate <= start {
                        continue;
                    }
                    let ambiguous = timezone.to_ambiguous_timestamp(candidate);
                    if matches!(ambiguous.offset(), AmbiguousOffset::Gap { .. }) {
                        continue;
                    }
                    let candidate = ambiguous
                        .earlier()
                        .map_err(|error| format!("cron occurrence is invalid: {error}"))?;
                    // In the second passage through a repeated hour, later
                    // civil minutes can still have earlier absolute timestamps.
                    if after < candidate {
                        return Ok(candidate);
                    }
                }
            }
            date = tomorrow(date)?;
        }
    }

    /// Count matches in a civil range, before removing nonexistent clock times.
    /// Full dates cost one match test each, even for an every-minute schedule.
    fn count_civil(&self, start: DateTime, end: DateTime) -> Result<u64, String> {
        let mut date = start.date();
        let mut count = 0;
        loop {
            if self.cron.matches_date(date) {
                count += if start.date() < date && date < end.date() {
                    self.cron.times_per_day()
                } else {
                    self.cron
                        .times()
                        .filter(|&time| {
                            let candidate = DateTime::from_parts(date, time);
                            start <= candidate && candidate < end
                        })
                        .count() as u64
                };
            }
            if date == end.date() {
                return Ok(count);
            }
            date = tomorrow(date)?;
        }
    }
}

fn tomorrow(date: Date) -> Result<Date, String> {
    date.tomorrow()
        .map_err(|_| "cron exceeds the supported calendar range".to_owned())
}
