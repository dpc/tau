//! Cold replay of timer schedules, prompts and replacements.
use tau_proto::{ExtensionName, ProtocolVersion};

use super::*;

fn at(seconds: u64) -> UnixMicros {
    UnixMicros::new(seconds * 1_000_000)
}

fn extension(name: &str, timer_fired: bool) -> PromptSubmissionSource {
    PromptSubmissionSource::Extension {
        name: ExtensionName::parse(name).expect("publisher"),
        timer_fired,
    }
}

fn schedule(call: &str, interval: Option<u64>) -> ToolStarted {
    let mut args = vec![
        ("action", text_result("schedule".into())),
        ("timer_id", text_result("wake".into())),
        ("message", text_result("wake".into())),
        ("delay_seconds", CborValue::Integer(10.into())),
    ];
    if let Some(seconds) = interval {
        args.push(("interval_seconds", CborValue::Integer(seconds.into())));
    }
    started(call, "agent-one", cbor_map(args))
}

fn cancel() -> ToolStarted {
    started(
        "cancel",
        "agent-one",
        cbor_map(vec![
            ("action", text_result("cancel".into())),
            ("timer_id", text_result("wake".into())),
        ]),
    )
}

fn configured(name: &str, version: Option<ProtocolVersion>) -> TimerRuntime {
    let mut state = runtime();
    state.configure_timer_publisher(ExtensionName::parse(name).expect("publisher"), version);
    state
}

fn fire(state: &mut TimerRuntime, seconds: u64) -> String {
    let mut due = state.collect_due(at(seconds));
    assert_eq!(due.len(), 1);
    due.remove(0).ctx_id
}

struct Replay(ManualExtensionRuntime<TimerRuntime>);

impl Replay {
    fn new(name: &str, version: Option<ProtocolVersion>) -> Self {
        let input = configured_input(CborValue::Map(Vec::new()), Default::default(), []);
        Self(
            TauExtensionRunner::new(UtilsExtension)
                .start_manual_loop(
                    Cursor::new(input),
                    SharedWriter::default(),
                    configured(name, version),
                )
                .expect("start timer replay runtime"),
        )
    }

    fn deliver(&mut self, time: UnixMicros, event: Event) {
        handle_delivery(
            &mut self.0,
            HarnessOutputMessage::deliver_replay(time, event),
        )
        .expect("replay fact");
    }

    fn success(&mut self, seconds: u64, start: ToolStarted) {
        let result = ToolResult {
            call_id: start.call_id.clone(),
            tool_name: start.tool_name.clone(),
            captured_output: None,
            presentation: Default::default(),
            tool_type: ToolType::Function,
            result: text_result("ok".into()),
            provider_content: Vec::new(),
            kind: ToolResultKind::Final,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        };
        self.deliver(at(seconds), Event::ToolStarted(start));
        self.deliver(at(seconds), Event::ToolResult(result));
    }

    fn prompt(
        &mut self,
        time: UnixMicros,
        ctx: &str,
        source: PromptSubmissionSource,
        steered: bool,
    ) {
        let prompt = AgentPromptSteered {
            internal_content: None,
            delayed: false,
            self_compaction_terminal: None,
            inference_activation: false,
            submission_source: source,
            agent_id: AgentId::parse("agent-one").expect("agent"),
            text: "Timer `wake` fired: wake".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: PromptMessageClass::Internal,
            internal_kind: None,
            ctx_id: Some(ctx.to_owned()),
        };
        self.deliver(
            time,
            if steered {
                Event::AgentPromptSteered(prompt)
            } else {
                Event::AgentPromptSubmitted(submitted_prompt_from_steered(&prompt))
            },
        );
    }

    fn progress(&self) -> Option<(UnixMicros, u64)> {
        self.0
            .state()
            .timers
            .get(&TimerKey {
                agent_id: AgentId::parse("agent-one").expect("agent"),
                timer_id: "wake".to_owned(),
            })
            .map(|timer| (timer.next_fire_at().expect("deadline"), timer.fired_count))
    }

    fn resume(&mut self) -> &mut TimerRuntime {
        let state = self.0.state_mut();
        state
            .complete_agent_replay(&AgentReplayComplete {
                timer_presets_pending: false,
                agent_id: AgentId::parse("agent-one").expect("agent"),
                session_id: None,
                error: None,
            })
            .expect("resume");
        state
    }
}

#[test]
fn recurring_timer_initial_delay_matches_live_and_replay() {
    for (delay, first) in [(None, 97), (Some(13), 23)] {
        let mut args = vec![
            ("action", text_result("schedule".into())),
            ("timer_id", text_result("wake".into())),
            ("message", text_result("wake".into())),
            ("interval_seconds", CborValue::Integer(87.into())),
        ];
        if let Some(delay) = delay {
            args.push(("delay_seconds", CborValue::Integer(delay.into())));
        }
        let call = started("schedule", "agent-one", cbor_map(args));
        let mut live = configured("std-utils", Some(tau_proto::PROTOCOL_VERSION));
        live.handle_live_tool(&call, at(10)).expect("live schedule");
        assert!(live.collect_due(at(first - 1)).is_empty());
        let fired = fire(&mut live, first);

        let mut replay = Replay::new("std-utils", Some(tau_proto::PROTOCOL_VERSION));
        replay.success(10, call);
        assert_eq!(replay.progress(), Some((at(first), 0)));
        assert!(replay.0.state_mut().collect_due(at(first)).is_empty());

        let replay = replay.resume();
        assert!(replay.collect_due(at(first - 1)).is_empty());
        assert_eq!(fire(replay, first), fired);
        assert!(replay.collect_due(at(first + 86)).is_empty());
        assert_eq!(fire(replay, first + 87), fire(&mut live, first + 87));
    }
}

#[test]
fn numeric_prompt_sources_and_same_id_reuse() {
    for (source, applies) in [
        (PromptSubmissionSource::HumanUi, false),
        (PromptSubmissionSource::DelegatedTask, false),
        (PromptSubmissionSource::HarnessInternal, true),
        (extension("old-utils", true), true),
        (extension("std-utils", false), true),
        (extension("std-utils", true), true),
    ] {
        for steered in [false, true] {
            for interval in [None, Some(60)] {
                let mut replay = Replay::new("std-utils", Some(tau_proto::PROTOCOL_VERSION));
                replay.success(0, schedule("schedule", interval));
                replay.prompt(at(10), "timer:wake:1", source.clone(), steered);
                let expected = match (applies, interval) {
                    (true, Some(seconds)) => Some((at(10 + seconds), 1)),
                    (true, None) => None,
                    (false, _) => Some((at(10), 0)),
                };
                assert_eq!(replay.progress(), expected, "{source:?}, steered={steered}");
                if applies && interval.is_none() {
                    replay.success(40, schedule("reschedule", None));
                    assert_eq!(replay.progress(), Some((at(50), 0)));
                }
                replay.0.finish().expect("finish replay");
            }
        }
    }
}

#[test]
fn numeric_interval_uses_timestamp_not_count() {
    let mut replay = Replay::new("std-utils", Some(tau_proto::PROTOCOL_VERSION));
    replay.success(0, schedule("first", Some(60)));
    replay.success(600000, cancel());
    replay.success(600000, schedule("second", Some(86400)));
    let first_due = 600010;
    for (stamp, expected) in [
        (at(600001), at(first_due)),
        (at(first_due), at(first_due + 86400)),
        (
            at(first_due + 86400 * 10000 + 1),
            at(first_due + 86400 * 10001),
        ),
        (UnixMicros::new(u64::MAX), UnixMicros::new(u64::MAX)),
    ] {
        replay.prompt(
            stamp,
            "timer:wake:10000",
            extension("std-utils", true),
            true,
        );
        assert_eq!(replay.progress(), Some((expected, 10000)));
    }
}

#[test]
fn wall_clock_replay_uses_collection_time_despite_recording_skew() {
    let call = started(
        "schedule",
        "agent-one",
        cbor_map(vec![
            ("action", text_result("schedule".into())),
            ("timer_id", text_result("wake".into())),
            ("message", text_result("wake".into())),
            ("daily_time", text_result("08:00".into())),
            ("utc", CborValue::Bool(true)),
        ]),
    );
    let version = Some(tau_proto::PROTOCOL_VERSION);
    let start = 7 * 3600;
    let first = 8 * 3600;
    let tomorrow = first + 86400;
    let mut live = configured("utils", version);
    live.handle_live_tool(&call, at(start)).expect("live");
    let ctx = fire(&mut live, first);
    let next = fire(&mut live, tomorrow);
    for (recorded, steered) in [(first - 1, false), (tomorrow + 1, true)] {
        let mut replay = Replay::new("utils", version);
        replay.success(start, call.clone());
        replay.prompt(at(recorded), &ctx, extension("utils", true), steered);
        assert_eq!(replay.progress(), Some((at(tomorrow), 1)));
        let resumed = replay.resume();
        assert!(resumed.collect_due(at(first)).is_empty());
        assert_eq!(fire(resumed, tomorrow), next);
    }

    // Earlier tagged wakes have no collection timestamp.
    let mut replay = Replay::new("utils", version);
    replay.success(start, call);
    let (tagged, _) = ctx.rsplit_once('.').expect("collection suffix");
    replay.prompt(at(tomorrow), tagged, extension("utils", true), false);
    assert_eq!(replay.progress(), Some((at(tomorrow + 86400), 1)));
}

#[test]
fn tagged_interval_restores_exact_live_progress() {
    let call = schedule("first", Some(60));
    let mut live = configured("utils-a", Some(tau_proto::PROTOCOL_VERSION));
    live.handle_live_tool(&call, at(0)).expect("live");
    let first = fire(&mut live, 10);
    let second = fire(&mut live, 70);
    assert!(first.ends_with(".70000000"));
    assert!(second.ends_with(".130000000"));
    for order in [[&first, &second], [&second, &first]] {
        let mut replay = Replay::new("utils-a", Some(tau_proto::PROTOCOL_VERSION));
        replay.success(0, call.clone());
        for ctx in [order[0], order[1], &second] {
            replay.prompt(at(80), ctx, extension("utils-a", true), true);
        }
        assert_eq!(replay.progress(), Some((at(130), 2)));
    }
    let mut live = configured("utils-a", Some(tau_proto::PROTOCOL_VERSION));
    live.handle_live_tool(&call, at(0)).expect("live");
    let mut replay = Replay::new("utils-a", Some(tau_proto::PROTOCOL_VERSION));
    replay.success(0, call);
    replay.prompt(
        at(50),
        &fire(&mut live, 190),
        extension("utils-a", true),
        true,
    );
    assert_eq!(replay.progress(), Some((at(250), 1)));
}

#[test]
fn tagged_wakes_follow_firing_publisher_across_renames() {
    for interval in [None, Some(60)] {
        let call = schedule("first", interval);
        let mut live = configured("utils-a", Some(tau_proto::PROTOCOL_VERSION));
        live.handle_live_tool(&call, at(0)).expect("live");
        let from_a = fire(&mut live, 10);
        let mut renamed = Replay::new("utils-b", Some(tau_proto::PROTOCOL_VERSION));
        assert!(!renamed.0.state().owns_presets());
        renamed.success(0, call.clone());
        let from_b = fire(renamed.resume(), 10);
        assert_ne!(from_a, from_b);
        for steered in [false, true] {
            for (ctx, publisher, reader) in [
                (&from_a, "utils-a", "utils-a"),
                (&from_a, "utils-a", "utils-b"),
                (&from_b, "utils-b", "utils-c"),
            ] {
                let mut replay = Replay::new(reader, Some(tau_proto::PROTOCOL_VERSION));
                replay.success(0, call.clone());
                for wrong in [
                    extension("utils-x", true),
                    extension(publisher, false),
                    PromptSubmissionSource::HumanUi,
                    PromptSubmissionSource::DelegatedTask,
                    PromptSubmissionSource::HarnessInternal,
                ] {
                    replay.prompt(at(90), ctx, wrong, steered);
                    assert_eq!(replay.progress(), Some((at(10), 0)));
                }
                replay.prompt(at(90), ctx, extension(publisher, true), steered);
                assert_eq!(replay.progress(), interval.map(|_| (at(70), 1)));
            }
        }
    }
}

#[test]
fn hosts_without_timer_flag_emit_numeric_but_still_verify_tags() {
    let call = schedule("first", None);
    let mut live = configured("utils-a", Some(tau_proto::PROTOCOL_VERSION));
    live.handle_live_tool(&call, at(0)).expect("schedule");
    let tagged = fire(&mut live, 10);
    for version in [None, Some(ProtocolVersion::new(29, 2))] {
        let mut old = configured("utils-a", version);
        old.handle_live_tool(&call, at(0)).expect("schedule");
        assert_eq!(fire(&mut old, 10), "timer:wake:1");
        for steered in [false, true] {
            let mut replay = Replay::new("utils-b", version);
            replay.success(0, call.clone());
            for wrong in [
                extension("utils-b", false),
                PromptSubmissionSource::HumanUi,
                PromptSubmissionSource::DelegatedTask,
                PromptSubmissionSource::HarnessInternal,
            ] {
                replay.prompt(at(10), &tagged, wrong, steered);
                assert_eq!(replay.progress(), Some((at(10), 0)));
            }
            replay.prompt(at(10), &tagged, extension("utils-a", false), steered);
            assert_eq!(replay.progress(), None);
        }
    }
}

#[test]
fn malformed_tags_never_fall_back_to_numeric() {
    for interval in [None, Some(60)] {
        let call = schedule("first", interval);
        let mut live = configured("utils-a", Some(tau_proto::PROTOCOL_VERSION));
        live.handle_live_tool(&call, at(0)).expect("live");
        let ctx = fire(&mut live, 10);
        let bare = ctx.strip_suffix(".70000000").unwrap_or(&ctx);
        let tag = bare.strip_prefix("timer:wake:1.").expect("tag");
        assert_eq!(tag.len(), 32);
        assert!(
            tag.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        let mut replay = Replay::new("utils-a", Some(tau_proto::PROTOCOL_VERSION));
        replay.success(0, call);
        for bad in [
            "timer:wake:1.".to_owned(),
            ctx.replace(tag, "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
            format!("{ctx}.extra"),
            format!("{bare}.+1"),
            format!("{bare}.18446744073709551616"),
            if interval.is_some() {
                bare.to_owned()
            } else {
                format!("{bare}.123")
            },
        ] {
            replay.prompt(at(10), &bad, extension("utils-a", true), true);
            assert_eq!(replay.progress(), Some((at(10), 0)), "{bad}");
        }
    }
}

#[test]
fn parked_steer_cannot_retire_same_id_replacement() {
    for first in [None, Some(60)] {
        for second in [None, Some(60)] {
            let mut live = configured("std-utils", Some(tau_proto::PROTOCOL_VERSION));
            let mut replay = Replay::new("std-utils", Some(tau_proto::PROTOCOL_VERSION));
            let prefix = "a".repeat(80);
            let v1 = schedule(&format!("{prefix}1"), first);
            live.handle_live_tool(&v1, at(0)).expect("schedule");
            let stale = fire(&mut live, 10);
            replay.success(0, v1);
            if first.is_some() {
                live.handle_live_tool(&cancel(), at(11)).expect("cancel");
                replay.success(11, cancel());
            }
            let v2 = schedule(&format!("{prefix}2"), second);
            live.handle_live_tool(&v2, at(12)).expect("replacement");
            replay.success(12, v2);
            replay.prompt(at(30), &stale, extension("std-utils", true), true);
            assert_eq!(replay.progress(), Some((at(22), 0)));
            let fresh = fire(&mut live, 22);
            replay.prompt(at(31), &fresh, extension("std-utils", true), true);
            assert_eq!(replay.progress(), second.map(|_| (at(82), 1)));
        }
    }
}

#[test]
fn preset_steer_does_not_consume_tool_replacement() {
    let call = schedule("wake", None);
    let preset = tau_proto::timer_preset::AgentTimerPresetsApplied {
        session_id: tau_proto::SessionId::parse("session-a").expect("session"),
        agent_id: call.agent_id.clone(),
        started_at: at(0),
        previous_end: None,
        timers: BTreeMap::from([(
            "wake".into(),
            serde_json::from_value(serde_json::json!({"delay_seconds":10,"message":"wake"}))
                .expect("preset"),
        )]),
    };
    let mut live = configured("std-utils", Some(tau_proto::PROTOCOL_VERSION));
    live.apply_presets(&preset);
    live.replay_complete_agents.insert(call.agent_id.clone());
    let stale = fire(&mut live, 10);
    let mut replay = Replay::new("std-utils", Some(tau_proto::PROTOCOL_VERSION));
    replay.0.state_mut().apply_presets(&preset);
    replay.success(11, call);
    replay.prompt(at(12), &stale, extension("std-utils", true), true);
    assert_eq!(replay.progress(), Some((at(21), 0)));
    assert!(replay.0.state_mut().collect_due(at(21)).is_empty());
    assert_ne!(fire(replay.resume(), 21), stale);
}

#[test]
fn duplicate_live_schedule_reports_error_instead_of_success() {
    let frames = run_default_frames(["first", "second"].map(|id| {
        let mut call = schedule(id, None);
        call.tool_name = tau_proto::ToolName::new("work_timer");
        HarnessOutputMessage::deliver_live(UnixMicros::now(), Event::ToolStarted(call))
    }));
    let mut rejected = false;
    for frame in frames {
        if let HarnessInputMessage::Emit(emit) = frame {
            match *emit.event {
                Event::ToolResultReported(result) => assert_ne!(result.call_id.as_str(), "second"),
                Event::ToolErrorReported(error) if error.call_id.as_str() == "second" => {
                    rejected = rendered(error.details.as_ref().expect("diagnostic"))
                        .contains("already active")
                }
                _ => {}
            }
        }
    }
    assert!(rejected);
}
