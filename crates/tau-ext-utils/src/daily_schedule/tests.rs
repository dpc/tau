use super::*;
use crate::cron_schedule::CronSchedule;

fn central_europe_timezone() -> TimeZone {
    TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").expect("Central European timezone")
}

/// Daily UTC schedules choose the first occurrence strictly after the
/// scheduling instant, including an exact-minute boundary.
#[test]
fn utc_occurrence_is_strictly_after_the_anchor() {
    let schedule = DailySchedule::parse("08:00", WallClockZone::Utc).expect("schedule");
    let exact = UnixMicros::new(1_767_254_400_000_000); // 2026-01-01 08:00Z

    assert_eq!(
        schedule.next_after(exact, None).expect("next"),
        UnixMicros::new(1_767_340_800_000_000)
    );
}

/// Spring-forward gaps skip the invalid local date rather than shifting the
/// requested wall-clock time.
#[test]
fn nonexistent_local_time_skips_the_date() {
    let schedule = DailySchedule::parse("02:30", WallClockZone::Local).expect("schedule");
    let central_europe = central_europe_timezone();
    let before_gap = UnixMicros::new(1_774_740_600_000_000); // 2026-03-28 23:30Z

    assert_eq!(
        schedule
            .next_after_in_timezone(before_gap, &central_europe)
            .expect("next"),
        UnixMicros::new(1_774_830_600_000_000) // 2026-03-30 00:30Z
    );
}

/// Fall-back ambiguity resolves to the earlier real instant and therefore
/// yields one firing for that local date.
#[test]
fn ambiguous_local_time_uses_the_earlier_occurrence() {
    let schedule = DailySchedule::parse("02:30", WallClockZone::Local).expect("schedule");
    let central_europe = central_europe_timezone();
    let before_fold = UnixMicros::new(1_792_884_600_000_000); // 2026-10-24 23:30Z

    assert_eq!(
        schedule
            .next_after_in_timezone(before_fold, &central_europe)
            .expect("next"),
        UnixMicros::new(1_792_888_200_000_000) // 2026-10-25 00:30Z
    );
    let micros = |s: &str| unix_micros(s.parse::<Timestamp>().expect("timestamp")).expect("micros");
    let first = micros("2026-10-25T00:30:00Z");
    let repeated = micros("2026-10-25T01:30:00Z");
    let tomorrow = micros("2026-10-26T01:30:00Z");
    assert_eq!(
        schedule
            .next_after(first, Some(&central_europe))
            .expect("next"),
        tomorrow
    );
    assert_eq!(
        schedule
            .advance_past(first, repeated, Some(&central_europe))
            .expect("advance"),
        (tomorrow, 1)
    );
}

/// Parser validation keeps the model-visible format closed and canonical.
#[test]
fn parser_requires_exact_twenty_four_hour_time() {
    for invalid in ["8:00", "08:0", "24:00", "08:60", "aa:bb", "08:00:00"] {
        assert!(
            DailySchedule::parse(invalid, WallClockZone::Local).is_err(),
            "{invalid}"
        );
    }
    let schedule = DailySchedule::parse("08:05", WallClockZone::Local).expect("valid");
    assert_eq!(schedule.display_time(), "08:05");
    assert!(!schedule.is_utc());
}

/// Exact overdue counting uses calendar arithmetic rather than one conversion
/// per elapsed day, so a centuries-wide replay gap remains practical.
#[test]
fn large_overdue_gap_has_exact_count() {
    let schedule = DailySchedule::parse("08:00", WallClockZone::Utc).expect("schedule");
    let first = unix_micros("2000-01-01T08:00:00Z".parse::<Timestamp>().expect("first"))
        .expect("first micros");
    let now =
        unix_micros("2500-01-01T09:00:00Z".parse::<Timestamp>().expect("now")).expect("now micros");

    let (next, count) = schedule.advance_past(first, now, None).expect("advance");

    assert_eq!(count, 182_623);
    assert_eq!(
        next,
        unix_micros("2500-01-02T08:00:00Z".parse::<Timestamp>().expect("next"))
            .expect("next micros")
    );
}

/// A weekly local schedule skips the missing Sunday in March, without
/// shifting to Monday or drifting by an hour after the transition.
#[test]
fn weekly_gap_coalesces_only_matching_sundays() {
    let micros = |s: &str| unix_micros(s.parse::<Timestamp>().expect("timestamp")).expect("micros");
    let tz = central_europe_timezone();
    let schedule = DailySchedule::parse("02:30", WallClockZone::Local)
        .expect("clock time")
        .on_weekday("sunday")
        .expect("weekday");
    let first = micros("2026-03-22T01:30:00Z");
    let next = micros("2026-04-05T00:30:00Z");
    assert_eq!(schedule.next_after(first, Some(&tz)).expect("next"), next);
    assert_eq!(
        schedule
            .advance_past(first, next, Some(&tz))
            .expect("advance"),
        (micros("2026-04-12T00:30:00Z"), 2)
    );
    // A timezone refresh preserves the already-due Mar 29 deadline from a
    // fixed UTC+02 host, even though CET skips that Sunday's 02:30.
    assert_eq!(
        schedule
            .advance_past(micros("2026-03-29T00:30:00Z"), next, Some(&tz))
            .expect("advance retained deadline"),
        (micros("2026-04-12T00:30:00Z"), 2)
    );
}

/// A forward jump exactly at the next occurrence still removes dates from
/// the calendar count between the first and next deadlines.
#[test]
fn coalescing_skips_a_missing_date_when_next_is_the_transition() {
    let ts = |s: &str| s.parse::<Timestamp>().expect("timestamp");
    let micros = |t| unix_micros(t).expect("microseconds");
    let transition = ts("2011-12-30T10:00:00Z");

    // Minimal TZif v1: one transition, two local-time types, four abbreviation
    // bytes. Like Apia's date-line move, the jump skips all of December 30.
    let mut tzif = b"TZif".to_vec();
    tzif.extend([0; 16]); // Version byte and reserved bytes.
    for count in [0_i32, 0, 0, 1, 2, 4] {
        tzif.extend(count.to_be_bytes());
    }
    tzif.extend(
        i32::try_from(transition.as_second())
            .expect("TZif v1 time")
            .to_be_bytes(),
    );
    tzif.push(1); // Switch to the second local-time type.
    tzif.extend((-10_i32 * 3600).to_be_bytes());
    tzif.extend([0, 0]); // Standard time, abbreviation at offset 0.
    tzif.extend((14_i32 * 3600).to_be_bytes());
    tzif.extend([0, 2]); // Standard time, abbreviation at offset 2.
    tzif.extend(b"A\0B\0");
    let zone = TimeZone::tzif("Test/DateLine", &tzif).expect("timezone");

    let daily = DailySchedule::parse("00:00", WallClockZone::Local).expect("daily schedule");
    let cron = CronSchedule::parse("0 0 * * *", WallClockZone::Local).expect("cron schedule");
    let first = micros(ts("2011-12-28T10:00:00Z"));
    let now = micros(ts("2011-12-30T09:59:59Z"));
    let expected = (micros(transition), 2);
    assert_eq!(daily.advance_past(first, now, Some(&zone)), Ok(expected));
    assert_eq!(cron.advance_past(first, now, Some(&zone)), Ok(expected));

    // A TZif without a POSIX tail may report its final transition again.
    // Check the iterator directly: counting can hide one stale transition.
    let end = ts("2012-01-01T10:00:00Z");
    for start in [transition, ts("2011-12-31T10:00:00Z")] {
        assert!(
            transitions_between(&zone, start, end).next().is_none(),
            "unexpected transition after {start}"
        );
    }
}
