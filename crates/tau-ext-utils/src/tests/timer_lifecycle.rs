use tau_proto::{AgentRuntimeIndicator, SessionAgentUnloaded, SessionId, ToolCancelled};

use super::*;

// Keep presence tests independent of wall-clock polling between input frames.
fn future() -> UnixMicros {
    UnixMicros::new(4_102_444_800_000_000) // 2100-01-01
}

fn agent(id: &str) -> AgentId {
    AgentId::parse(id).expect("agent id")
}

fn session() -> SessionId {
    SessionId::parse("timer-test").expect("session id")
}

fn session_started() -> HarnessOutputMessage {
    HarnessOutputMessage::deliver(Event::SessionStarted(tau_proto::SessionStarted {
        session_id: session(),
        reason: tau_proto::SessionStartReason::Resume,
    }))
}

fn unload(id: &str) -> HarnessOutputMessage {
    HarnessOutputMessage::deliver(Event::SessionAgentUnloaded(SessionAgentUnloaded {
        session_id: session(),
        agent_id: agent(id),
    }))
}

fn boundary(id: &str, pending: bool, error: Option<&str>) -> HarnessOutputMessage {
    HarnessOutputMessage::deliver(Event::AgentReplayComplete(AgentReplayComplete {
        timer_presets_pending: pending,
        agent_id: agent(id),
        session_id: Some(session()),
        error: error.map(str::to_owned),
    }))
}

fn timer_call(id: &str, call: &str, args: Vec<(&str, CborValue)>) -> ToolStarted {
    let mut invoke = started(call, id, cbor_map(args));
    invoke.tool_name = tau_proto::ToolName::new("work_timer");
    invoke
}

fn schedule(id: &str, call: &str) -> ToolStarted {
    timer_call(
        id,
        call,
        vec![
            ("action", text_result("schedule".into())),
            ("delay_seconds", CborValue::Integer(10.into())),
            ("message", text_result("wake".into())),
        ],
    )
}

fn list(id: &str, call: &str) -> HarnessOutputMessage {
    HarnessOutputMessage::deliver(Event::ToolStarted(timer_call(
        id,
        call,
        vec![("action", text_result("list".into()))],
    )))
}

fn committed(start: ToolStarted, time: UnixMicros) -> [HarnessOutputMessage; 2] {
    let result = ToolResult {
        call_id: start.call_id.clone(),
        tool_name: start.tool_name.clone(),
        tool_type: ToolType::Function,
        captured_output: None,
        presentation: Default::default(),
        result: CborValue::Null,
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: start.originator.clone(),
    };
    [
        HarnessOutputMessage::deliver_replay(time, Event::ToolStarted(start)),
        HarnessOutputMessage::deliver_replay(time, Event::ToolResult(result)),
    ]
}

fn events(frames: &[HarnessInputMessage]) -> Vec<&Event> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => Some(emit.event.as_ref()),
            _ => None,
        })
        .collect()
}

fn receipt(events: &[&Event], call: &str) -> (usize, u64) {
    events
        .iter()
        .enumerate()
        .find_map(|(index, event)| match event {
            Event::ToolResultReported(result) if result.call_id.as_str() == call => {
                Some((index, result.display.as_ref()?.stats.matches.unwrap_or(0)))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing tool result for {call}"))
}

fn declarations<'a>(events: &'a [&Event], id: &str) -> Vec<&'a [AgentRuntimeIndicator]> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::AgentRuntimeIndicatorsDeclared(decl) if decl.agent_id.as_str() == id => {
                Some(decl.indicators.as_slice())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn timer_presence_stays_quiet_while_unloaded_and_republishes_after_reload() {
    let start = schedule("worker", "schedule");
    let frames = run_default_frames(
        [
            session_started(),
            HarnessOutputMessage::deliver_live(future(), Event::ToolStarted(start.clone())),
            list("peer", "before-unload"),
            unload("worker"),
            boundary("peer", false, None),
            list("peer", "during-unload"),
        ]
        .into_iter()
        .chain(committed(start, future()))
        .chain([boundary("worker", false, None)]),
    );
    let events = events(&frames);
    let before = receipt(&events, "before-unload").0;
    let during = receipt(&events, "during-unload").0;
    assert_eq!(
        declarations(&events[..before], "worker"),
        [&[AgentRuntimeIndicator::TimerScheduled][..]]
    );
    assert!(declarations(&events[before..during], "worker").is_empty());
    assert_eq!(
        declarations(&events[during..], "worker"),
        [&[AgentRuntimeIndicator::TimerScheduled][..]]
    );
}

#[test]
fn unrelated_agent_cannot_publish_timer_presence_during_restore() {
    for pending in [false, true] {
        let mut input = vec![session_started()];
        input.extend(committed(schedule("worker", "schedule"), future()));
        input.extend([boundary("peer", false, None), list("peer", "mid-replay")]);
        if pending {
            input.extend([
                boundary("worker", true, None),
                boundary("peer", false, None),
                list("peer", "pending-presets"),
                HarnessOutputMessage::deliver(Event::AgentTimerPresetsAbandoned(
                    tau_proto::timer_preset::AgentTimerPresetsAbandoned {
                        agent_id: agent("worker"),
                        session_id: session(),
                    },
                )),
            ]);
        } else {
            input.push(boundary("worker", false, Some("corrupt history")));
        }

        let frames = run_default_frames(input);
        let events = events(&frames);
        if pending {
            let marker = receipt(&events, "pending-presets").0;
            assert!(declarations(&events[..marker], "worker").is_empty());
            assert_eq!(
                declarations(&events[marker..], "worker"),
                [&[AgentRuntimeIndicator::TimerScheduled][..]]
            );
        } else {
            assert!(declarations(&events, "worker").is_empty());
        }
    }
}

#[test]
fn unload_replay_fires_only_committed_timer_once() {
    // Drive deliveries without polling the real clock during the initial live
    // setup, then explicitly poll in the unload and replay gaps.
    let output = SharedWriter::default();
    let mut state = runtime();
    state.timer_tool_name = Some(tau_proto::ToolName::new("work_timer"));
    let input = configured_input(CborValue::Map(Vec::new()), Default::default(), []);
    let mut runtime = TauExtensionRunner::new(UtilsExtension)
        .start_manual_loop(Cursor::new(input), output.clone(), state)
        .expect("start timer runtime");
    runtime.state_mut().handle = Some(runtime.handle());

    let at = UnixMicros::new(1);
    let accepted = schedule("worker", "accepted");
    let cancelled = schedule("worker", "cancelled");
    let cancellation = Event::ToolCancelled(ToolCancelled {
        output: None,
        captured_output: None,
        presentation: Default::default(),
        call_id: cancelled.call_id.clone(),
        tool_name: cancelled.tool_name.clone(),
        tool_type: ToolType::Function,
        display: None,
    });
    for frame in [
        HarnessOutputMessage::deliver_live(at, Event::ToolStarted(accepted.clone())),
        HarnessOutputMessage::deliver_live(at, Event::ToolStarted(cancelled.clone())),
        HarnessOutputMessage::deliver(cancellation.clone()),
        unload("worker"),
    ] {
        handle_delivery(&mut runtime, frame).expect("deliver live fact");
    }
    runtime
        .state_mut()
        .fire_due_now()
        .expect("poll while unloaded");
    handle_delivery(&mut runtime, list("peer", "while-unloaded")).expect("mark unload");

    for frame in committed(accepted, at).into_iter().chain([
        HarnessOutputMessage::deliver_replay(at, Event::ToolStarted(cancelled)),
        HarnessOutputMessage::deliver_replay(at, cancellation),
    ]) {
        handle_delivery(&mut runtime, frame).expect("replay fact");
    }
    runtime.state_mut().fire_due_now().expect("poll mid-replay");
    handle_delivery(&mut runtime, list("peer", "during-replay")).expect("mark replay");
    handle_delivery(&mut runtime, boundary("worker", false, None)).expect("finish replay");
    runtime
        .state_mut()
        .fire_due_now()
        .expect("poll after boundary");
    runtime.finish().expect("flush timer output");

    let frames = read_frames(output);
    let events = events(&frames);
    receipt(&events, "accepted");
    receipt(&events, "cancelled");
    let marker = receipt(&events, "during-replay").0;
    let fires: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| match event {
            Event::ExtInternalPromptSubmitRequest(request) => {
                assert!(index > marker, "timer fired before replay completed");
                Some(request.content.body())
            }
            _ => None,
        })
        .collect();
    assert_eq!(fires, ["Timer `accepted` fired: wake"]);
}

#[test]
fn unloaded_timers_free_quota_and_cannot_displace_loaded_timers_on_replay() {
    let workers = ["worker-a", "worker-b", "worker-c", "worker-d", "worker-e"];
    let [first, b, c, d, replacement] = workers;
    let schedules = |id| (0..MAX_TIMERS_PER_AGENT).map(move |i| schedule(id, &format!("{id}-{i}")));
    let restore_first = || schedules(first).flat_map(|start| committed(start, future()));
    let mut input = vec![session_started()];
    for id in &workers[..4] {
        input.extend(schedules(id).flat_map(|start| committed(start, future())));
        input.push(boundary(id, false, None));
    }

    input.push(unload(first));
    input.extend(
        schedules(replacement)
            .map(|start| HarnessOutputMessage::deliver_live(future(), Event::ToolStarted(start))),
    );
    input.push(list(replacement, "replacement-filled"));
    input.extend(restore_first());
    input.extend([boundary(first, false, None), list(first, "overcommit")]);
    for id in [b, c, d, replacement] {
        input.push(list(id, id));
    }

    input.extend([unload(first), unload(replacement)]);
    input.extend(restore_first());
    input.extend([boundary(first, false, None), list(first, "restored")]);

    let frames = run_default_frames(input);
    let events = events(&frames);
    let count = MAX_TIMERS_PER_AGENT as u64;
    let (before, allocated) = receipt(&events, "replacement-filled");
    assert_eq!(allocated, count);
    let (overcommit, restored) = receipt(&events, "overcommit");
    assert_eq!(restored, 0);
    assert!(declarations(&events[before..overcommit], first).is_empty());
    for id in [b, c, d, replacement] {
        assert_eq!(receipt(&events, id).1, count, "quota changed for {id}");
    }
    assert_eq!(receipt(&events, "restored").1, count);
    assert_eq!(
        declarations(&events[overcommit..], first),
        [&[AgentRuntimeIndicator::TimerScheduled][..]]
    );
}
