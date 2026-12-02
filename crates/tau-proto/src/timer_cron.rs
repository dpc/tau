//! The five-field crontab expression shared by timer calls and presets.

use jiff::civil::{Date, Time};

/// Maximum size of a timer crontab expression in bytes.
pub const MAX_CRON_BYTES: usize = 256;

/// Parsed crontab fields, independent of timezone.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimerCron {
    /// Safely displayable expression with normalized whitespace.
    expression: String,
    /// Minutes numbered 0 through 59.
    minutes: u64,
    /// Hours numbered 0 through 23.
    hours: u64,
    /// Days of the month numbered 1 through 31.
    month_days: u64,
    /// Months numbered 1 through 12.
    months: u64,
    /// Days of the week numbered from Sunday (0, also 7).
    week_days: u64,
    /// Cron combines day fields with AND when either starts with a star.
    intersect_days: bool,
}

impl TimerCron {
    /// Parse an expression and reject schedules with no matching calendar date.
    pub fn parse(expression: &str) -> Result<Self, String> {
        if expression.len() > MAX_CRON_BYTES {
            return Err(format!("cron must be at most {MAX_CRON_BYTES} bytes"));
        }
        let fields: Vec<_> = expression.split_ascii_whitespace().collect();
        let [minute, hour, dom, month, dow] = fields.as_slice() else {
            return Err(
                "cron requires five fields: minute hour day-of-month month day-of-week".to_owned(),
            );
        };
        let schedule = Self {
            expression: fields.join(" "),
            minutes: parse_field(minute, "minute", 0, 59, &[])?,
            hours: parse_field(hour, "hour", 0, 23, &[])?,
            month_days: parse_field(dom, "day-of-month", 1, 31, &[])?,
            months: parse_field(
                month,
                "month",
                1,
                12,
                &[
                    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov",
                    "dec",
                ],
            )?,
            week_days: parse_field(
                dow,
                "day-of-week",
                0,
                7,
                &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
            )?,
            intersect_days: dom.starts_with('*') || dow.starts_with('*'),
        };
        if !schedule.has_matching_date() {
            return Err("cron does not match any calendar date".to_owned());
        }
        Ok(schedule)
    }

    /// Return the validated expression with fields separated by one space.
    pub fn expression(&self) -> &str {
        &self.expression
    }

    /// Return the scheduled times on one matching date in increasing order.
    pub fn times(&self) -> impl Iterator<Item = Time> + '_ {
        set_bits(self.hours).flat_map(|hour| {
            set_bits(self.minutes).map(move |minute| Time::constant(hour as i8, minute as i8, 0, 0))
        })
    }

    /// Return the number of scheduled times on each matching date.
    pub fn times_per_day(&self) -> u64 {
        u64::from(self.hours.count_ones() * self.minutes.count_ones())
    }

    /// Test the expression's calendar fields against a civil date.
    pub fn matches_date(&self, date: Date) -> bool {
        if !contains(self.months, date.month() as u8) {
            return false;
        }
        let dom = contains(self.month_days, date.day() as u8);
        let dow = date.weekday().to_sunday_zero_offset() as u8;
        let dow = contains(self.week_days, dow) || (dow == 0 && contains(self.week_days, 7));
        if self.intersect_days {
            dom && dow
        } else {
            dom || dow
        }
    }

    fn has_matching_date(&self) -> bool {
        // The Gregorian calendar and its weekdays repeat every 400 years.
        (2000..2400).any(|year| {
            set_bits(self.months).any(|month| {
                (1..=31).any(|day| {
                    Date::new(year, month as i8, day).is_ok_and(|date| self.matches_date(date))
                })
            })
        })
    }
}

fn set_bits(mut bits: u64) -> impl Iterator<Item = u8> {
    std::iter::from_fn(move || {
        let next = bits.trailing_zeros();
        (bits != 0).then(|| {
            bits &= bits - 1;
            next as u8
        })
    })
}

fn contains(bits: u64, value: u8) -> bool {
    bits & (1 << value) != 0
}

fn parse_field(field: &str, name: &str, min: u8, max: u8, names: &[&str]) -> Result<u64, String> {
    field.split(',').try_fold(0, |bits, item| {
        parse_item(item, min, max, names)
            .map(|item_bits| bits | item_bits)
            .ok_or_else(|| format!("invalid cron {name} field (expected values in {min}..={max})"))
    })
}

fn parse_item(item: &str, min: u8, max: u8, names: &[&str]) -> Option<u64> {
    let (range, step) = match item.split_once('/') {
        Some((range, step)) => (range, decimal(step).filter(|step| *step > 0)?),
        None => (item, 1),
    };
    let value = |text: &str| {
        names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(text))
            .map(|i| i as u8 + min)
            .or_else(|| decimal(text).filter(|value| (min..=max).contains(value)))
    };
    let (start, end) = if range == "*" {
        (min, max)
    } else if let Some((start, end)) = range.split_once('-') {
        (value(start)?, value(end)?)
    } else if range == item {
        let start = value(range)?;
        (start, start)
    } else {
        return None;
    };
    (start <= end).then(|| {
        (start..=end)
            .step_by(usize::from(step))
            .fold(0, |bits, value| bits | (1 << value))
    })
}

fn decimal(value: &str) -> Option<u8> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}
