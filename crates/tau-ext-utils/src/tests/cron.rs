use jiff::Timestamp;

use super::*;

fn at(instant: &str) -> UnixMicros {
    unix_micros(instant.parse::<Timestamp>().expect("valid timestamp"))
}

fn unix_micros(timestamp: Timestamp) -> UnixMicros {
    UnixMicros::new(u64::try_from(timestamp.as_microsecond()).expect("nonnegative timestamp"))
}

fn next(expression: &str, after: &str) -> UnixMicros {
    CronSchedule::parse(expression, WallClockZone::Utc)
        .expect("valid cron")
        .next_after(at(after), None)
        .expect("next firing")
}

#[test]
fn cron_selects_times_and_dates_with_crontab_rules() {
    for (expression, after, expected) in [
        (
            "0,15-45/15 9,17 * Jan MON-FRI",
            "2026-01-02T09:30:00Z",
            "2026-01-02T09:45:00Z",
        ),
        (
            "0,15-45/15 9,17 * Jan MON-FRI",
            "2026-01-02T17:45:01Z",
            "2026-01-05T09:00:00Z",
        ),
        (
            "0 9 13 * mon",
            "2026-01-13T08:00:00Z",
            "2026-01-13T09:00:00Z",
        ),
        (
            "0 9 13 * mon",
            "2026-01-13T09:00:00Z",
            "2026-01-19T09:00:00Z",
        ),
        (
            "0 9 */2 * mon",
            "2026-01-05T09:00:00Z",
            "2026-01-19T09:00:00Z",
        ),
        (
            "0 9 31 feb 0",
            "2026-02-01T09:00:00Z",
            "2026-02-08T09:00:00Z",
        ),
        ("0 9 * * 7", "2026-01-02T17:45:00Z", "2026-01-04T09:00:00Z"),
        (
            "0 9 29 feb *",
            "2096-02-29T09:00:00Z",
            "2104-02-29T09:00:00Z",
        ),
    ] {
        assert_eq!(
            next(expression, after),
            at(expected),
            "{expression} after {after}"
        );
    }
}

#[test]
fn cron_skips_spring_gap_and_counts_only_real_matches_in_downtime() {
    let tz = eastern_timezone();
    let daily = CronSchedule::parse("30 2 * * *", WallClockZone::Local).expect("valid cron");
    assert_eq!(
        daily.next_after(at("2026-03-08T06:00:00Z"), Some(&tz)),
        Ok(at("2026-03-09T06:30:00Z"))
    );
    let dense = CronSchedule::parse("* * * * *", WallClockZone::Local).expect("valid cron");
    let first = at("2026-03-08T06:58:00Z");
    assert_eq!(
        dense.advance_past(first, at("2026-03-08T06:59:30Z"), Some(&tz)),
        Ok((at("2026-03-08T07:00:00Z"), 2))
    );
    assert_eq!(
        dense.advance_past(first, at("2026-03-09T07:00:00Z"), Some(&tz)),
        Ok((at("2026-03-09T07:01:00Z"), 1443))
    );
}

#[test]
fn cron_uses_the_earlier_instant_in_a_repeated_hour() {
    let tz = eastern_timezone();
    let schedule = CronSchedule::parse("0,30 1,2 * * *", WallClockZone::Local).expect("valid cron");
    let first = at("2026-11-01T05:00:00Z");
    assert_eq!(
        schedule.next_after(at("2026-11-01T04:30:00Z"), Some(&tz)),
        Ok(first)
    );
    assert_eq!(
        schedule.advance_past(first, at("2026-11-01T06:10:00Z"), Some(&tz)),
        Ok((at("2026-11-01T07:00:00Z"), 2))
    );
}

#[test]
fn cron_tool_only_accepts_one_valid_schedule_and_displays_it() {
    let args = |expression: &str, extra| {
        let mut fields = vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("timer_id", CborValue::Text("queue".to_owned())),
            ("cron", CborValue::Text(expression.to_owned())),
            ("message", CborValue::Text("check queue".to_owned())),
        ];
        if let Some(field) = extra {
            fields.push(field);
        }
        cbor_map(fields)
    };
    for expression in [
        "@daily",
        "0 9 * *",
        "0 9 * * * echo",
        "60 9 * * *",
        "0 9 * * 8",
        "*/0 9 * * *",
        "0 15-9 * * *",
        "0, 9 * * *",
        "0 9 31 feb *",
        "0 9 * * mo\u{1b}n",
    ] {
        assert!(
            parse_action(&args(expression, None), "cron").is_err(),
            "{expression:?}"
        );
    }
    for field in [
        ("daily_time", CborValue::Text("09:00".to_owned())),
        ("weekday", CborValue::Text("monday".to_owned())),
        ("delay_seconds", CborValue::Integer(60.into())),
        ("interval_seconds", CborValue::Integer(60.into())),
        ("utc", CborValue::Text("true".to_owned())),
    ] {
        assert!(parse_action(&args("0 9 * * *", Some(field)), "cron").is_err());
    }
    let action = parse_action(
        &args("*/15  9 * * mon-fri", Some(("utc", CborValue::Bool(true)))),
        "cron",
    )
    .expect("valid cron call");
    let TimerAction::Schedule(args) = action else {
        panic!("schedule action");
    };
    assert_eq!(
        schedule_display_args(Some(&args.timer_id), &args.timing),
        "schedule queue cron '*/15 9 * * mon-fri' UTC"
    );
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("valid agent");
    rt.replay_complete_agents.insert(agent.clone());
    let start = at("2026-01-05T09:00:00Z");
    schedule_timer(&mut rt, &agent, args, start).expect("install cron");
    assert!(
        rendered(&rt.list_timers(&agent, start).result)
            .contains("queue: due in 900s, cron '*/15 9 * * mon-fri' UTC")
    );
    let now = at("2026-01-05T09:45:00Z");
    let fires = rt.collect_due(now);
    assert_eq!(fires.len(), 1);
    assert!(
        fires[0]
            .prompt
            .contains("Coalesced 3 missed scheduled firings")
    );
    assert!(rt.collect_due(now).is_empty());
}

#[test]
fn resumed_cron_preset_coalesces_missed_matches_or_starts_after_resume() {
    let start = at("2026-01-05T09:45:00Z");
    let agent = AgentId::parse("agent-one").expect("valid agent");
    for fire_if_missed in [true, false] {
        let mut rt = runtime();
        rt.replay_complete_agents.insert(agent.clone());
        let applied = tau_proto::timer_preset::AgentTimerPresetsApplied {
            session_id: tau_proto::SessionId::parse("session-a").expect("valid session"),
            agent_id: agent.clone(),
            started_at: start,
            previous_end: Some(at("2026-01-05T09:00:00Z")),
            timers: BTreeMap::from([("queue".to_owned(), serde_json::from_value(serde_json::json!({
                "cron": "*/15 9 * * mon-fri", "utc": true, "message": "check queue", "fire_if_missed": fire_if_missed
            })).expect("valid preset"))]),
        };
        rt.apply_presets(&applied);
        let fires = rt.collect_due(start);
        assert_eq!(fires.len(), usize::from(fire_if_missed));
        if let Some(fire) = fires.first() {
            assert!(fire.prompt.contains("Coalesced 3 missed scheduled firings"));
        }
        assert_eq!(rt.collect_due(at("2026-01-06T09:00:00Z")).len(), 1);
    }
}
