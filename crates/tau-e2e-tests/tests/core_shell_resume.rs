//! Gate 2 core-shell acceptance: cold state reconstruction plus one closed
//! four-sibling production-shell concurrency oracle.

use std::collections as path_std_collections;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use tau_e2e_tests::{
    DeterministicFixture, DurableSnapshot, ScenarioActionV2, ScenarioLaneV2, ScenarioV2,
};
use tau_proto::{
    CborValue, Event, HarnessInputMessage, PromptMessageClass, PromptOriginator,
    ProviderStopReason, SessionId, UiCreateAgent,
};

#[path = "deterministic_provider/daemon_support.rs"]
mod daemon_support;
use daemon_support::*;

const FAKE_PROVIDER: &str = env!("CARGO_BIN_EXE_tau-e2e-fake-provider");
const HARNESS_DAEMON: &str = env!("CARGO_BIN_EXE_tau-e2e-harness-daemon");
const SHELL_PROBE: &str = env!("CARGO_BIN_EXE_tau-e2e-shell-probe");
const SESSION: &str = "deterministic-e2e-session";

#[test]
fn core_shell_incremental_output_drives_model_cancellation()
-> Result<(), Box<dyn std::error::Error>> {
    use tau_e2e_tests::scenario::ShellStreamStep;
    const PROMPT: &str = "cancel the live shell after its sentinel";
    let probe_executable = resolve_executable(SHELL_PROBE).ok_or("missing shell probe")?;
    let scenario = ScenarioV2::new(
        "core-shell-stream",
        vec![ScenarioLaneV2 {
            ctx_id: "stream-lane".to_owned(),
            actions: [
                ShellStreamStep::Start,
                ShellStreamStep::Wait,
                ShellStreamStep::Cancel,
                ShellStreamStep::Receipt,
                ShellStreamStep::Finished,
            ]
            .into_iter()
            .map(|step| ScenarioActionV2::CoreShellStream {
                user_text: PROMPT.to_owned(),
                probe_executable: probe_executable.clone(),
                step,
            })
            .collect(),
        }],
    );
    let fixture = DeterministicFixture::new_core_shell_stream(
        "core_shell_incremental_output_drives_model_cancellation",
        &scenario,
        FAKE_PROVIDER,
    )?;
    let socket = fixture.socket_path("stream-shell");
    let daemon = spawn_daemon(&fixture, &socket, tau_harness::SessionLaunchStatus::New);
    let mut peer = connect_ui(&socket)?;
    create_agent_without_prompt(&mut peer)?;
    let agent_id = wait_agent_and_context_ready(&mut peer, false, fixture.shell_base())?;
    let started = Instant::now();
    submit_prompt(&mut peer, &agent_id, "stream-lane", PROMPT)?;
    let final_response = loop {
        let event = recv_observed_before(&mut peer, started + Duration::from_secs(45))?.event;
        if let Event::ProviderResponseFinished(response) = event
            && response.stop_reason == ProviderStopReason::EndTurn
        {
            break response;
        }
    };
    assert_eq!(
        assistant_text(&final_response.output_items),
        "stream observed and cancelled"
    );
    assert!(started.elapsed() < Duration::from_secs(45));
    assert!(fixture.shell_base().join(".tau-stream-started").exists());
    assert!(
        !fixture
            .shell_base()
            .join(".tau-stream-natural-exit")
            .exists()
    );
    disconnect_ui(&mut peer)?;
    daemon.finish()?;
    let events = DurableSnapshot::load(fixture.harness_state_dir(), &SessionId::parse(SESSION)?)?
        .agent_events
        .into_iter()
        .map(|record| record.event)
        .collect::<Vec<_>>();
    let updates = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| match event {
            Event::ToolOutputUpdated(update)
                if update.output.call_id.as_str() == "stream-child" =>
            {
                assert!(update.output.text.contains("tau-stream-live-sentinel"));
                Some(index)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(updates.len(), 1);
    let cancel = events.iter().position(|event| matches!(event,
        Event::ProviderResponseFinished(response) if response.output_items.iter().any(|item|
            matches!(item, tau_proto::ContextItem::ToolCall(call) if call.call_id.as_str() == "stream-cancel")
        )
    )).expect("model must issue cancellation");
    let terminal = events
        .iter()
        .position(|event| match event {
            Event::ToolBackgroundError(error) => error.call_id.as_str() == "stream-child",
            _ => false,
        })
        .expect("cancelled child terminal");
    assert!(updates[0] < cancel && cancel < terminal);
    fixture.assert_consumed()?;
    Ok(())
}

/// The production shell endpoint and generic bus commit one result for two
/// observing UIs and deliver that ToolData to a provider exactly once.
#[test]
fn core_shell_endpoint_output_activates_exactly_once() -> Result<(), Box<dyn std::error::Error>> {
    let scenario = ScenarioV2::new(
        "shell-endpoint",
        vec![ScenarioLaneV2 {
            ctx_id: "core-shell-lane".to_owned(),
            actions: vec![ScenarioActionV2::Text {
                user_text: "endpoint-completed".to_owned(),
                response: "received shell result".to_owned(),
            }],
        }],
    );
    let fixture = DeterministicFixture::new_core_shell(
        "core_shell_endpoint_activating",
        &scenario,
        FAKE_PROVIDER,
    )?;
    let socket = fixture.socket_path("shell-endpoint");
    let daemon = spawn_daemon(&fixture, &socket, tau_harness::SessionLaunchStatus::New);
    let selectors = [
        tau_shell_interaction::REPLY_EVENT.parse()?,
        tau_proto::EventName::AGENT_PASSIVE_CONTEXT_APPENDED,
        tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
    ];
    let mut peer = connect_ui_with_selectors(&socket, &selectors)?;
    create_agent_without_prompt(&mut peer)?;
    let agent = wait_agent_and_context_ready(&mut peer, false, fixture.shell_base())?;
    let mut observer = connect_ui_with_selectors(&socket, &selectors)?;
    recv_until_session_replay_complete(&mut observer)?;
    let session: SessionId = SESSION.parse()?;
    let mut observing_client = tau_shell_interaction::Client::new(session.clone());
    observer.send(&tau_shell_interaction::request_message(
        &observing_client.discover(),
    ))?;
    let observer_deadline = Instant::now() + Duration::from_secs(10);
    while observing_client.endpoints().count() == 0 {
        let delivery = match observer
            .recv_timeout(observer_deadline.saturating_duration_since(Instant::now()))?
        {
            tau_socket::SocketReceive::Message {
                message: tau_proto::HarnessOutputMessage::Deliver(delivery),
            } => delivery,
            tau_socket::SocketReceive::Message { .. } => continue,
            _ => return Err("observer discovery deadline/disconnect".into()),
        };
        observing_client.observe(&delivery);
    }
    let mut client = tau_shell_interaction::Client::new(session.clone());
    peer.send(&tau_shell_interaction::request_message(&client.discover()))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut sent = false;
    let mut finished = false;
    loop {
        let delivery =
            match peer.recv_timeout(deadline.saturating_duration_since(Instant::now()))? {
                tau_socket::SocketReceive::Message {
                    message: tau_proto::HarnessOutputMessage::Deliver(delivery),
                } => delivery,
                tau_socket::SocketReceive::Message { .. } => continue,
                _ => return Err("endpoint result deadline/disconnect".into()),
            };
        let update = client.observe(&delivery);
        assert!(update.diagnostics.is_empty(), "{:?}", update.diagnostics);
        finished |= update
            .events
            .iter()
            .any(|event| matches!(event, Event::ShellCommandFinished(_)));
        if let Event::AgentPassiveContextAppended(append) = delivery.event.as_ref() {
            assert!(finished, "terminal must precede append");
            assert_eq!(append.agent_id, agent);
            assert_eq!(append.publisher.as_str(), "core-shell");
            assert!(append.inference_activation);
            assert!(append.text.contains("exit_code: 7"));
            assert!(append.text.contains("out(no_nl) endpoint-completed"));
            let path = append
                .text
                .lines()
                .find_map(|line| line.strip_prefix("full_output_path: "))
                .expect("projected output must spill");
            assert_eq!(
                std::fs::read_to_string(path)?,
                format!(
                    "out(no_nl) endpoint-completed{}",
                    "</tau_background_result>".repeat(310)
                )
            );
            break;
        }
        for request in update.requests {
            peer.send(&tau_shell_interaction::request_message(&request))?;
        }
        if !sent
            && client
                .endpoints()
                .any(|endpoint| endpoint.target.instance.as_str() == "core-shell")
        {
            let request = client.execute(
                &format!(
                    "!!core-shell printf %s 'endpoint-completed{}'; exit 7",
                    "</tau_background_result>".repeat(310)
                ),
                Some(agent.clone()),
            )?;
            peer.send(&tau_shell_interaction::request_message(&request))?;
            // A duplicate live intent crosses the same opaque bus but cannot
            // run twice.
            peer.send(&tau_shell_interaction::request_message(&request))?;
            sent = true;
        }
    }
    loop {
        let delivery =
            match observer.recv_timeout(deadline.saturating_duration_since(Instant::now()))? {
                tau_socket::SocketReceive::Message {
                    message: tau_proto::HarnessOutputMessage::Deliver(delivery),
                } => delivery,
                tau_socket::SocketReceive::Message { .. } => continue,
                _ => return Err("second observer missed passive output".into()),
            };
        if matches!(
            delivery.event.as_ref(),
            Event::AgentPassiveContextAppended(_)
        ) {
            break;
        }
    }
    loop {
        let delivery = recv_shell_delivery(&mut peer, deadline)?;
        if let Event::ProviderResponseFinished(response) = delivery.event.as_ref() {
            assert_eq!(
                assistant_text(&response.output_items),
                "received shell result"
            );
            break;
        }
    }
    // Recover a still-running private command through a fresh UI correlation.
    // The snapshot row must carry the original private scope all the way
    // through the production bus, not merely in the endpoint's decoded DTO.
    create_agent_without_prompt_with_privacy(&mut peer, true)?;
    let private_agent = wait_agent_and_context_ready(&mut peer, false, fixture.shell_base())?;
    let private_request = client.execute(
        &format!("!core-shell {}", fixture.shell_recovery_hold_command()?),
        Some(private_agent.clone()),
    )?;
    peer.send(&tau_shell_interaction::request_message(&private_request))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let delivery = recv_shell_delivery(&mut peer, deadline)?;
        let update = client.observe(&delivery);
        if update.events.iter().any(|event| {
            matches!(event, Event::UiShellCommand(command)
            if command.command_id.as_str() == private_request.context.request_id)
        }) {
            break;
        }
    }
    let mut recovering = tau_shell_interaction::Client::new(session.clone());
    observer.send(&tau_shell_interaction::request_message(
        &recovering.discover(),
    ))?;
    let mut recovered = false;
    let mut recovery_query = None;
    loop {
        let delivery = recv_shell_delivery(&mut observer, deadline)?;
        let reply = tau_shell_interaction::decode_reply(&delivery.event);
        let update = recovering.observe(&delivery);
        for request in update.requests {
            recovery_query = Some(request.context.request_id.clone());
            observer.send(&tau_shell_interaction::request_message(&request))?;
        }
        if let Some(reply) = reply {
            match reply.response {
                tau_shell_interaction::Response::Running { command }
                    if command.command.command_id.as_str()
                        == private_request.context.request_id =>
                {
                    assert_eq!(reply.context.agent_id.as_ref(), Some(&private_agent));
                    let Event::ExtensionEvent(event) = delivery.event.as_ref() else {
                        panic!("custom snapshot");
                    };
                    assert_eq!(event.agent_id(), Some(&private_agent));
                    assert_eq!(update.events.len(), 1, "fresh client recovers private row");
                    recovered = true;
                }
                tau_shell_interaction::Response::RunningComplete
                    if recovery_query.as_ref() == Some(&reply.context.request_id) =>
                {
                    assert!(recovered, "query ended without the active private command");
                    break;
                }
                tau_shell_interaction::Response::Finished(command)
                    if command.command_id.as_str() == private_request.context.request_id =>
                {
                    panic!("private command ended before recovery: {command:?}");
                }
                _ => {}
            }
        }
    }
    for cancel in client.cancel(Some(&private_agent)) {
        peer.send(&tau_shell_interaction::request_message(&cancel))?;
    }
    loop {
        let delivery = recv_shell_delivery(&mut peer, deadline)?;
        if client.observe(&delivery).events.iter().any(|event| {
            matches!(
                event, Event::ShellCommandFinished(command)
                    if command.command_id.as_str() == private_request.context.request_id
            )
        }) {
            break;
        }
    }
    disconnect_ui(&mut observer)?;
    disconnect_ui(&mut peer)?;
    daemon.finish()?;
    let debug = std::fs::read_to_string(
        fixture
            .harness_state_dir()
            .join("sessions")
            .join(SESSION)
            .join("events.jsonl"),
    )?;
    assert!(
        debug.contains("endpoint-completed"),
        "public positive control"
    );
    assert!(
        !debug.contains("private-running-recovery-marker"),
        "private snapshot leaked"
    );
    let snapshot = DurableSnapshot::load(fixture.harness_state_dir(), &session)?;
    assert_eq!(
        snapshot
            .agent_events
            .iter()
            .filter(|record| matches!(record.event, Event::AgentPassiveContextAppended(_)))
            .count(),
        1
    );
    assert!(!snapshot.agent_events.iter().any(|record| matches!(
        record.event,
        Event::ExtensionEvent(_)
            | Event::AgentPromptSubmitted(_)
            | Event::UiShellCommand(_)
            | Event::ShellCommandFinished(_)
    )));
    assert_eq!(
        snapshot
            .agent_events
            .iter()
            .filter(|record| matches!(record.event, Event::AgentPromptStarted(_)))
            .count(),
        1
    );
    fixture.assert_consumed()?;
    Ok(())
}

/// Preserve authenticated metadata while waiting under one causal deadline.
fn recv_shell_delivery(
    peer: &mut tau_socket::SocketPeer,
    deadline: Instant,
) -> Result<tau_proto::EventDelivery, Box<dyn std::error::Error>> {
    loop {
        match peer.recv_timeout(deadline.saturating_duration_since(Instant::now()))? {
            tau_socket::SocketReceive::Message {
                message: tau_proto::HarnessOutputMessage::Deliver(delivery),
            } => return Ok(delivery),
            tau_socket::SocketReceive::Message { .. } => {}
            _ => return Err("shell delivery deadline/disconnect".into()),
        }
    }
}

/// Proves one fake-provider terminal containing four sibling production shell
/// calls reaches the ext-shell worker pool concurrently rather than serially.
#[test]
fn core_shell_four_sibling_commands_overlap() -> Result<(), Box<dyn std::error::Error>> {
    run_core_shell_four_sibling_commands(true)
}

/// Proves a route that advertises one-call guidance still preserves a violating
/// four-call provider terminal and its complete continuation losslessly.
#[test]
fn core_shell_four_sibling_commands_remain_lossless_when_capability_false()
-> Result<(), Box<dyn std::error::Error>> {
    run_core_shell_four_sibling_commands(false)
}

fn run_core_shell_four_sibling_commands(
    advertise_parallel: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    const PROMPT: &str = "run four deterministic sibling shell commands";
    const RESPONSE: &str = "parallel shell commands completed";
    let probe_executable = resolve_executable(SHELL_PROBE)
        .ok_or("the deterministic shell concurrency probe is not executable")?;
    let call_ids = std::array::from_fn(|index| {
        tau_proto::ToolCallId::new(format!("parallel-shell-{}", index + 1))
    });
    let wait_call_id = tau_proto::ToolCallId::new("parallel-wait-all");
    let scenario = ScenarioV2::new(
        "core-shell-parallel",
        vec![ScenarioLaneV2 {
            ctx_id: "core-shell-parallel-lane".to_owned(),
            actions: vec![
                ScenarioActionV2::CoreShellParallelCalls {
                    user_text: PROMPT.to_owned(),
                    advertise_parallel,
                    call_ids: call_ids.clone(),
                    probe_executable,
                },
                ScenarioActionV2::CoreShellParallelWaits {
                    user_text: PROMPT.to_owned(),
                    advertise_parallel,
                    call_ids: call_ids.clone(),
                    wait_call_id: wait_call_id.clone(),
                },
                ScenarioActionV2::CoreShellParallelResult {
                    user_text: PROMPT.to_owned(),
                    advertise_parallel,
                    call_ids: call_ids.clone(),
                    wait_call_id: wait_call_id.clone(),
                    response: RESPONSE.to_owned(),
                },
            ],
        }],
    );
    let fixture = DeterministicFixture::new_core_shell_parallel(
        if advertise_parallel {
            "core_shell_four_sibling_commands_overlap"
        } else {
            "core_shell_four_sibling_commands_capability_false"
        },
        &scenario,
        FAKE_PROVIDER,
    )?;
    let socket = fixture.socket_path("parallel-shell");
    let daemon = spawn_daemon(&fixture, &socket, tau_harness::SessionLaunchStatus::New);
    let mut peer = connect_ui(&socket)?;
    create_agent_without_prompt(&mut peer)?;
    let agent_id = wait_agent_and_context_ready(&mut peer, false, fixture.shell_base())?;
    submit_prompt(&mut peer, &agent_id, "core-shell-parallel-lane", PROMPT)?;
    let final_response = recv_end_turn_with_sibling_handoff(
        &mut peer,
        &agent_id,
        &call_ids,
        fixture.shell_base(),
        PROMPT,
    )?;
    assert_eq!(assistant_text(&final_response.output_items), RESPONSE);
    disconnect_ui(&mut peer)?;
    daemon.finish()?;

    let events = fixture.published_trace_events()?;
    let sibling_terminal = events
        .iter()
        .filter_map(|event| match event {
            Event::ProviderResponseFinished(response) => {
                let calls = response
                    .output_items
                    .iter()
                    .filter_map(|item| match item {
                        tau_proto::ContextItem::ToolCall(call) => Some(call),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                (calls.len() == 4 && calls.iter().all(|call| call.name.as_str() == "shell"))
                    .then_some(calls)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(sibling_terminal.len(), 1);
    assert_eq!(
        sibling_terminal[0]
            .iter()
            .map(|call| &call.call_id)
            .collect::<Vec<_>>(),
        call_ids.iter().collect::<Vec<_>>()
    );

    let first_terminal = events
        .iter()
        .position(|event| match event {
            Event::ProviderToolResult(result) => call_ids.contains(&result.call_id),
            Event::ProviderToolError(error) => call_ids.contains(&error.call_id),
            _ => false,
        })
        .expect("parallel shell calls must terminate");
    let request_positions = call_ids
        .iter()
        .enumerate()
        .map(|(index, call_id)| {
            let expected = sibling_terminal[0][index];
            let positions = events
                .iter()
                .enumerate()
                .filter_map(|(index, event)| {
                    matches!(
                        event,
                        Event::ToolRequest(request)
                            if &request.call_id == call_id
                                && request.tool_name == expected.name
                                && request.tool_type == expected.tool_type
                                && request.arguments == expected.arguments
                                && request.agent_id == agent_id
                    )
                    .then_some(index)
                })
                .collect::<Vec<_>>();
            assert_eq!(positions.len(), 1, "canonical request must be unique");
            positions[0]
        })
        .collect::<Vec<_>>();
    let started_positions = call_ids
        .iter()
        .enumerate()
        .map(|(index, call_id)| {
            let expected = sibling_terminal[0][index];
            let positions = events
                .iter()
                .enumerate()
                .filter_map(|(index, event)| {
                    matches!(
                        event,
                        Event::ToolStarted(started)
                            if &started.call_id == call_id
                                && started.tool_name == expected.name
                                && started.arguments == expected.arguments
                                && started.agent_id == agent_id
                    )
                    .then_some(index)
                })
                .collect::<Vec<_>>();
            assert_eq!(positions.len(), 1, "tool start must be unique");
            positions[0]
        })
        .collect::<Vec<_>>();
    assert!(
        request_positions
            .iter()
            .chain(&started_positions)
            .all(|position| *position < first_terminal),
        "all sibling requests and starts must precede any terminal: requests={request_positions:?}, starts={started_positions:?}, terminal={first_terminal}"
    );
    let background_results = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolBackgroundResult(result) if call_ids.contains(&result.call_id) => {
                Some(&result.call_id)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(background_results.len(), 4);
    assert_eq!(
        background_results,
        call_ids.iter().rev().collect::<Vec<_>>(),
        "fixture-released probes must complete in reverse request order"
    );
    assert_eq!(
        background_results
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        call_ids.iter().collect::<std::collections::BTreeSet<_>>(),
        "each shell call must produce exactly one real background result"
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::ToolBackgroundError(error) if call_ids.contains(&error.call_id)
    )));
    let aggregate = events
        .iter()
        .find_map(|event| match event {
            Event::ProviderToolResult(result) if result.call_id == wait_call_id => {
                Some(&result.result)
            }
            _ => None,
        })
        .expect("plural wait aggregate");
    let CborValue::Map(root) = aggregate else {
        panic!("plural wait aggregate must be a map");
    };
    let CborValue::Array(members) = root
        .iter()
        .find_map(|(key, value)| (key == &CborValue::Text("results".to_owned())).then_some(value))
        .expect("plural wait results")
    else {
        panic!("plural wait results must be an array");
    };
    assert_eq!(
        members
            .iter()
            .map(|member| {
                let CborValue::Map(entries) = member else {
                    panic!("plural wait member must be a map");
                };
                entries
                    .iter()
                    .find_map(|(key, value)| {
                        (key == &CborValue::Text("cause".to_owned())).then_some(value)
                    })
                    .and_then(|value| match value {
                        CborValue::Text(value) => Some(value.clone()),
                        _ => None,
                    })
                    .expect("plural member text call id")
            })
            .collect::<Vec<_>>(),
        call_ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "aggregate order must remain provider request order despite reverse completion",
    );

    // Debug traces abbreviate strings. Timing is authoritative source data,
    // so read complete canonical captures from the durable store.
    let canonical_events =
        DurableSnapshot::load(fixture.harness_state_dir(), &SessionId::parse(SESSION)?)?
            .agent_events
            .into_iter()
            .map(|record| record.event)
            .collect::<Vec<_>>();
    let intervals = call_ids
        .iter()
        .map(|call_id| shell_interval(&canonical_events, call_id))
        .collect::<Result<Vec<_>, _>>()?;
    assert!(
        intervals.windows(2).all(|pair| pair[0].end > pair[1].end),
        "completion handoff must end siblings in reverse request order: {intervals:?}"
    );
    let latest_start = intervals
        .iter()
        .map(|interval| interval.start)
        .max()
        .expect("four intervals");
    let earliest_end = intervals
        .iter()
        .map(|interval| interval.end)
        .min()
        .expect("four intervals");
    let first_start = intervals
        .iter()
        .map(|interval| interval.start)
        .min()
        .expect("four intervals");
    let last_end = intervals
        .iter()
        .map(|interval| interval.end)
        .max()
        .expect("four intervals");
    assert!(latest_start < earliest_end, "intervals lack common overlap");
    assert!(
        Duration::from_nanos(last_end - first_start) < Duration::from_secs(6),
        "parallel makespan exceeded six seconds: {intervals:?}"
    );
    for interval in &intervals {
        assert!(
            (Duration::from_millis(2_500)..=Duration::from_secs(5)).contains(&interval.elapsed)
        );
        assert!(interval.start < interval.end);
    }
    fixture.assert_consumed()?;
    Ok(())
}

/// Proves the bundled production core-shell restores a committed per-agent
/// workdir and performs a context-checked relative edit after a cold resume.
#[test]
fn core_shell_workdir_and_relative_edit_survive_cold_resume()
-> Result<(), Box<dyn std::error::Error>> {
    let nonce = format!("gate2-{}", std::process::id());
    let prompt_a = "set the closed project workdir and create the sentinel";
    let prompt_b = "resume and update the closed relative sentinel";
    let scenario = ScenarioV2::new(
        "core-shell-cold-resume",
        vec![ScenarioLaneV2 {
            ctx_id: "core-shell-lane".to_owned(),
            actions: vec![
                ScenarioActionV2::CoreShellWorkdirCall {
                    user_text: prompt_a.to_owned(),
                    call_id: "gate2-workdir".into(),
                },
                ScenarioActionV2::CoreShellWorkdirResult {
                    user_text: prompt_a.to_owned(),
                    call_id: "gate2-workdir".into(),
                    edit_call_id: "gate2-create".into(),
                    nonce: nonce.clone(),
                },
                ScenarioActionV2::CoreShellCreateResult {
                    user_text: prompt_a.to_owned(),
                    call_id: "gate2-create".into(),
                    response: "gate2 boot-a complete".to_owned(),
                },
                ScenarioActionV2::CoreShellResumeEditCall {
                    user_text: prompt_b.to_owned(),
                    call_id: "gate2-resume-edit".into(),
                    nonce: nonce.clone(),
                },
                ScenarioActionV2::CoreShellResumeEditResult {
                    user_text: prompt_b.to_owned(),
                    call_id: "gate2-resume-edit".into(),
                    response: "gate2 boot-b complete".to_owned(),
                },
            ],
        }],
    );
    let fixture = DeterministicFixture::new_core_shell(
        "core_shell_workdir_and_relative_edit_survive_cold_resume",
        &scenario,
        FAKE_PROVIDER,
    )?;
    let project = fixture.shell_base().join("project").canonicalize()?;
    let sentinel = project.join("resume-sentinel.txt");
    let wrong_path = fixture.shell_base().join("resume-sentinel.txt");
    assert!(!sentinel.exists());
    assert!(!wrong_path.exists());
    let canary = format!("outside-canary:{nonce}\n").into_bytes();
    std::fs::write(fixture.outside_canary(), &canary)?;

    let socket_a = fixture.socket_path("core-shell-a");
    let daemon_a = spawn_daemon(&fixture, &socket_a, tau_harness::SessionLaunchStatus::New);
    let mut peer_a = connect_ui(&socket_a)?;
    create_agent_without_prompt(&mut peer_a)?;
    let agent_id = wait_agent_and_context_ready(&mut peer_a, false, &project)?;
    submit_prompt(&mut peer_a, &agent_id, "core-shell-lane", prompt_a)?;
    let final_a = recv_end_turn(&mut peer_a)?;
    assert_eq!(
        assistant_text(&final_a.output_items),
        "gate2 boot-a complete"
    );
    // Headless Tau has no post-EndTurn UI-idle frame. Its quiescent cut is the
    // terminal response plus complete durable facts and process-group teardown;
    // Gate 1 separately owns the UI-idle oracle.
    disconnect_ui(&mut peer_a)?;
    daemon_a.finish()?;

    assert_eq!(
        std::fs::read(&sentinel)?,
        format!("before:{nonce}\n").as_bytes()
    );
    assert!(!wrong_path.exists());
    assert_eq!(std::fs::read(fixture.outside_canary())?, canary);
    let session_id = SessionId::parse(SESSION).expect("known-safe SessionId must be valid");
    let prefix = DurableSnapshot::load(fixture.harness_state_dir(), &session_id)?;
    assert_eq!(
        prefix.metadata_value("ext_core-shell_cwd")?,
        Some(CborValue::Text(project.display().to_string()))
    );
    assert_eq!(
        prefix
            .agent_events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentMetadataSet(set)
                    if set.key.as_str() == "ext_core-shell_cwd"
                        && set.value == CborValue::Text(project.display().to_string())
            ))
            .count(),
        1
    );
    assert_durable_sequence(
        &prefix.agent_events,
        prompt_a,
        &[
            (
                "gate2-workdir",
                "workdir",
                cbor_map(vec![("path", CborValue::Text("project".to_owned()))]),
                tau_proto::ToolOutput::new()
                    .custom_header("path", project.display().to_string())
                    .data(CborValue::Text(project.display().to_string()))
                    .into_cbor()
                    .expect("canonical workdir receipt"),
            ),
            (
                "gate2-create",
                "edit",
                edit_args(1, 1, format!("before:{nonce}\n"), ""),
                edit_result(2, format!("before:{nonce}\n").len()),
            ),
        ],
        "gate2 boot-a complete",
    )?;

    let socket_b = fixture.socket_path("core-shell-b");
    let daemon_b = spawn_daemon(
        &fixture,
        &socket_b,
        tau_harness::SessionLaunchStatus::Resumed,
    );
    let mut peer_b = connect_ui(&socket_b)?;
    let resumed_agent = wait_agent_and_context_ready(&mut peer_b, true, &project)?;
    assert_eq!(resumed_agent, agent_id);
    submit_prompt(&mut peer_b, &agent_id, "core-shell-b", prompt_b)?;
    let final_b = recv_end_turn(&mut peer_b)?;
    assert_eq!(
        assistant_text(&final_b.output_items),
        "gate2 boot-b complete"
    );
    disconnect_ui(&mut peer_b)?;
    daemon_b.finish()?;

    assert_eq!(
        std::fs::read(&sentinel)?,
        format!("before:{nonce}\nafter:{nonce}\n").as_bytes()
    );
    assert!(!wrong_path.exists());
    assert_eq!(std::fs::read(fixture.outside_canary())?, canary);
    let resumed = DurableSnapshot::load(fixture.harness_state_dir(), &session_id)?;
    resumed.require_prefix(&prefix)?;
    assert_eq!(resumed.agent_id, agent_id);
    assert_eq!(
        resumed.metadata_value("ext_core-shell_cwd")?,
        prefix.metadata_value("ext_core-shell_cwd")?
    );
    let suffix = &resumed.agent_events[prefix.agent_events.len()..];
    assert_durable_sequence(
        suffix,
        prompt_b,
        &[(
            "gate2-resume-edit",
            "edit",
            edit_args(
                1,
                2,
                format!("before:{nonce}\nafter:{nonce}\n"),
                &format!("before:{nonce}"),
            ),
            edit_result(3, format!("before:{nonce}\nafter:{nonce}\n").len()),
        )],
        "gate2 boot-b complete",
    )?;
    assert!(suffix.iter().all(|record| !matches!(
        &record.event,
        Event::AgentMetadataSet(set) if set.key.as_str() == "ext_core-shell_cwd"
    )));
    assert_eq!(
        suffix
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderToolResult(result) if result.call_id.as_str() == "gate2-resume-edit"
            ))
            .count(),
        1
    );
    fixture.assert_consumed()?;
    Ok(())
}

fn create_agent_without_prompt(
    peer: &mut tau_socket::SocketPeer,
) -> Result<(), Box<dyn std::error::Error>> {
    create_agent_without_prompt_with_privacy(peer, false)
}

/// Create an idle public or ephemeral endpoint target without provider work.
fn create_agent_without_prompt_with_privacy(
    peer: &mut tau_socket::SocketPeer,
    ephemeral: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    peer.send(&HarnessInputMessage::emit(Event::UiCreateAgent(
        UiCreateAgent {
            response_schema: None,
            request_id: format!("core-shell-resume-create-{ephemeral}"),
            literal: false,
            session_id: SESSION
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            role: "deterministic-e2e".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: None,
            message_class: PromptMessageClass::User,
            originator: PromptOriginator::User,
            ctx_id: Some("core-shell-lane".to_owned()),
            parent_agent: None,
            ephemeral,
        },
    )))?;
    Ok(())
}

fn wait_agent_and_context_ready(
    peer: &mut tau_socket::SocketPeer,
    resumed: bool,
    project: &std::path::Path,
) -> Result<tau_proto::AgentId, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut agent = None;
    let mut context_ready_agents = path_std_collections::HashSet::new();
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum ResumeStep {
        Start,
        Metadata,
        Load,
        AgentBoundary,
        Complete,
    }
    let mut step = ResumeStep::Start;
    while Instant::now() < deadline {
        let observed = recv_observed(peer)?;
        match observed.event {
            Event::SessionStarted(started)
                if resumed
                    && started.session_id.as_str() == SESSION
                    && started.reason == tau_proto::SessionStartReason::Resume
                    && step == ResumeStep::Start =>
            {
                step = ResumeStep::Metadata;
            }
            Event::SessionAgentLoaded(loaded)
                if !resumed
                    || (step == ResumeStep::Load && loaded.session_id.as_str() == SESSION) =>
            {
                if resumed {
                    if agent.as_ref() != Some(&loaded.agent_id) {
                        return Err(
                            "resumed session load disagrees with replayed metadata agent".into(),
                        );
                    }
                    step = ResumeStep::AgentBoundary;
                } else {
                    agent = Some(loaded.agent_id);
                }
            }
            Event::ExtensionContextReady(ready) => {
                context_ready_agents.insert(ready.agent_id);
            }
            Event::AgentMetadataSet(set)
                if resumed
                    && step == ResumeStep::Metadata
                    && observed.replay
                    && observed.recorded_at.is_some()
                    && set.key.as_str() == "ext_core-shell_cwd"
                    && set.value == CborValue::Text(project.display().to_string()) =>
            {
                agent = Some(set.agent_id);
                step = ResumeStep::Load;
            }
            Event::AgentReplayComplete(done)
                if resumed
                    && step == ResumeStep::AgentBoundary
                    && !observed.replay
                    && done.error.is_none()
                    && agent.as_ref() == Some(&done.agent_id)
                    && done
                        .session_id
                        .as_ref()
                        .is_some_and(|id| id.as_str() == SESSION) =>
            {
                step = ResumeStep::Complete;
            }
            Event::AgentReplayComplete(_) if resumed => {
                return Err("out-of-order or mismatched resumed agent replay boundary".into());
            }
            Event::SessionReplayComplete(done)
                if resumed
                    && step == ResumeStep::Complete
                    && !observed.replay
                    && done.error.is_none()
                    && done.session_id.as_str() == SESSION =>
            {
                return agent.ok_or_else(|| "resume boundary lacked agent".into());
            }
            Event::SessionReplayComplete(_) if resumed => {
                return Err("out-of-order or mismatched resumed session replay boundary".into());
            }
            Event::AgentMetadataSet(set)
                if !resumed
                    && set.key.as_str() == "ext_core-shell_cwd"
                    && set.value == CborValue::Text(project.display().to_string()) =>
            {
                // Boot A readiness is established by ExtensionContextReady
                // below.
            }
            _ => {}
        }
        if !resumed
            && let Some(agent_id) = &agent
            && context_ready_agents.contains(agent_id)
        {
            return Ok(agent_id.clone());
        }
    }
    Err("core-shell agent/context/replay readiness deadline exceeded".into())
}

fn recv_end_turn(
    peer: &mut tau_socket::SocketPeer,
) -> Result<tau_proto::ProviderResponseFinished, Box<dyn std::error::Error>> {
    loop {
        if let Event::ProviderResponseFinished(finished) = recv_event(peer)?
            && finished.stop_reason == ProviderStopReason::EndTurn
        {
            return Ok(finished);
        }
    }
}

fn recv_end_turn_with_sibling_handoff(
    peer: &mut tau_socket::SocketPeer,
    agent_id: &tau_proto::AgentId,
    call_ids: &[tau_proto::ToolCallId; 4],
    release_directory: &std::path::Path,
    prompt: &str,
) -> Result<tau_proto::ProviderResponseFinished, Box<dyn std::error::Error>> {
    let mut next_completion = call_ids.len();
    let mut started = path_std_collections::BTreeSet::new();
    let mut backgrounded = path_std_collections::BTreeSet::new();
    loop {
        match recv_event(peer)? {
            Event::ToolStarted(tool) if call_ids.contains(&tool.call_id) => {
                if started.insert(tool.call_id) && started.len() == call_ids.len() {
                    // A real independent input requests continuation, but the
                    // production minimum still gates each placeholder. Reuse
                    // the closed scenario's text and authenticated UI surface.
                    submit_prompt(peer, agent_id, "core-shell-parallel-lane", prompt)?;
                }
            }
            Event::ToolResultDisplay(result)
                if call_ids.contains(&result.call_id)
                    && result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder =>
            {
                if backgrounded.insert(result.call_id) && backgrounded.len() == call_ids.len() {
                    // Do not race a fast native result against the event reader
                    // on a loaded CI host. Probes begin measured work only
                    // after every ordinary minimum-gated
                    // placeholder has committed.
                    std::fs::write(
                        release_directory.join(".tau-parallel-backgrounded"),
                        b"ready",
                    )?;
                }
            }
            Event::ToolBackgroundResultDisplay(result) if call_ids.contains(&result.call_id) => {
                release_next_sibling(
                    &result.call_id,
                    call_ids,
                    release_directory,
                    &mut next_completion,
                )?;
            }
            Event::ProviderResponseFinished(finished)
                if finished.stop_reason == ProviderStopReason::EndTurn =>
            {
                if next_completion != 0 {
                    return Err(format!(
                        "end turn preceded {next_completion} sibling background results"
                    )
                    .into());
                }
                return Ok(finished);
            }
            _ => {}
        }
    }
}

fn release_next_sibling(
    completed_call_id: &tau_proto::ToolCallId,
    call_ids: &[tau_proto::ToolCallId; 4],
    release_directory: &std::path::Path,
    next_completion: &mut usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let expected_index = next_completion
        .checked_sub(1)
        .ok_or("received an extra sibling background result")?;
    let expected_call_id = &call_ids[expected_index];
    if completed_call_id != expected_call_id {
        return Err(format!(
            "sibling background result order changed: expected `{expected_call_id}`, got `{completed_call_id}`"
        )
        .into());
    }
    *next_completion = expected_index;
    if 0 < expected_index {
        std::fs::write(
            release_directory.join(format!(".tau-parallel-release-{expected_index}")),
            b"release",
        )?;
    }
    Ok(())
}

fn assistant_text(items: &[tau_proto::ContextItem]) -> String {
    items
        .iter()
        .find_map(|item| match item {
            tau_proto::ContextItem::Message(message) => Some(
                message
                    .content
                    .iter()
                    .map(|part| match part {
                        tau_proto::ContentPart::Text { text }
                        | tau_proto::ContentPart::SyntheticCompactionSummary { text }
                        | tau_proto::ContentPart::HarnessInternalText { text, .. } => text.as_str(),
                        tau_proto::ContentPart::UrlCitation { .. }
                        | tau_proto::ContentPart::CitationMetadataInvalid => "",
                    })
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default()
}

fn assert_durable_sequence(
    records: &[tau_core::PersistedAgentEvent],
    prompt: &str,
    calls: &[(&str, &str, CborValue, CborValue)],
    marker: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let positions = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| match &record.event {
            Event::AgentPromptSubmitted(value) if value.text == prompt => Some((index, "prompt")),
            Event::ProviderResponseFinished(value)
                if value.output_items.iter().any(|item| {
                    matches!(
                        item,
                        tau_proto::ContextItem::Message(message)
                            if message.content.iter().any(|part| matches!(
                                part, tau_proto::ContentPart::Text { text } if text == marker
                            ))
                    )
                }) =>
            {
                Some((index, "marker"))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if positions
        .iter()
        .filter(|(_, kind)| *kind == "prompt")
        .count()
        != 1
        || positions
            .iter()
            .filter(|(_, kind)| *kind == "marker")
            .count()
            != 1
    {
        return Err("durable prompt/final marker is not unique".into());
    }
    let prompt_position = positions
        .iter()
        .find(|(_, kind)| *kind == "prompt")
        .ok_or("missing durable prompt")?
        .0;
    let mut order = vec![prompt_position];
    for (call_id, tool_name, expected_arguments, expected_result) in calls {
        let calls = records
            .iter()
            .enumerate()
            .filter_map(|(index, record)| {
                matches!(
            &record.event,
            Event::ProviderResponseFinished(value) if value.output_items.iter().any(|item| matches!(
                item, tau_proto::ContextItem::ToolCall(call)
                    if call.call_id.as_str() == *call_id && call.name.as_str() == *tool_name
                        && &call.arguments == expected_arguments
            ))
        ).then_some(index)
            })
            .collect::<Vec<_>>();
        let results = records
            .iter()
            .enumerate()
            .filter_map(|(index, record)| {
                matches!(
                    &record.event,
                    Event::ProviderToolResult(result)
                        if result.call_id.as_str() == *call_id
                            && result.tool_name.as_str() == *tool_name
                    && result.kind == tau_proto::ToolResultKind::Final
                    && &result.result == expected_result
                )
                .then_some(index)
            })
            .collect::<Vec<_>>();
        if calls.len() != 1 || results.len() != 1 {
            return Err(format!("durable {call_id} call/result is not unique").into());
        }
        order.extend([calls[0], results[0]]);
        if records.iter().any(|record| {
            matches!(
                &record.event,
                Event::ProviderToolError(error) | Event::ToolError(error)
                    if error.call_id.as_str() == *call_id
            )
        }) {
            return Err(format!("durable {call_id} has a correlated error").into());
        }
    }
    order.push(
        positions
            .iter()
            .find(|(_, kind)| *kind == "marker")
            .ok_or("missing durable marker")?
            .0,
    );
    if !order.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(format!("durable lifecycle order mismatch: {order:?}").into());
    }
    Ok(())
}

fn cbor_map(fields: Vec<(&str, CborValue)>) -> CborValue {
    CborValue::Map(
        fields
            .into_iter()
            .map(|(key, value)| (CborValue::Text(key.to_owned()), value))
            .collect(),
    )
}

fn edit_args(start: i64, end: i64, text: String, context: &str) -> CborValue {
    cbor_map(vec![
        ("path", CborValue::Text("resume-sentinel.txt".to_owned())),
        (
            "edits",
            CborValue::Array(vec![cbor_map(vec![
                ("start_line", CborValue::Integer(start.into())),
                ("end_line_exclusive", CborValue::Integer(end.into())),
                ("newText", CborValue::Text(text)),
                ("context_line", CborValue::Text(context.to_owned())),
            ])]),
        ),
    ])
}

fn edit_result(new_max_valid_start_line: i64, total_bytes: usize) -> CborValue {
    cbor_map(vec![
        ("edits", CborValue::Integer(1_i64.into())),
        ("changed", CborValue::Bool(true)),
        (
            "new_max_valid_start_line",
            CborValue::Integer(new_max_valid_start_line.into()),
        ),
        (
            "total_bytes",
            CborValue::Integer((total_bytes as i64).into()),
        ),
    ])
}

fn resolve_executable(path: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;

    let candidate = PathBuf::from(path);
    (candidate
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        && Command::new(&candidate)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success()))
    .then(|| candidate.canonicalize().ok())
    .flatten()
}

/// One identity-tagged monotonic execution interval reported by a sibling
/// shell process.
#[derive(Debug)]
struct ShellInterval {
    /// Monotonic process-local start timestamp in nanoseconds.
    start: u64,
    /// Monotonic process-local end timestamp in nanoseconds.
    end: u64,
    /// Reported command duration.
    elapsed: Duration,
}

fn shell_interval(
    events: &[Event],
    call_id: &tau_proto::ToolCallId,
) -> Result<ShellInterval, Box<dyn std::error::Error>> {
    let output = events
        .iter()
        .find_map(|event| match event {
            Event::ToolBackgroundResult(result) if &result.call_id == call_id => result
                .captured_output
                .as_ref()
                .map(|output| output.text.as_str())
                .or_else(|| cbor_text_field(&result.result, "output")),
            _ => None,
        })
        .ok_or_else(|| format!("missing shell output for {call_id}"))?;
    let mut start = None;
    let mut end = None;
    let mut elapsed: Option<f64> = None;
    for field in output
        .strip_prefix("out ")
        .unwrap_or(output)
        .split_whitespace()
    {
        if let Some(value) = field.strip_prefix("start_ns=") {
            start = Some(value.parse()?);
        } else if let Some(value) = field.strip_prefix("end_ns=") {
            end = Some(value.parse()?);
        } else if let Some(value) = field.strip_prefix("elapsed_ms=") {
            elapsed = Some(value.parse()?);
        }
    }
    Ok(ShellInterval {
        start: start.ok_or("missing start_ns")?,
        end: end.ok_or("missing end_ns")?,
        elapsed: Duration::from_secs_f64(elapsed.ok_or("missing elapsed_ms")? / 1_000.0),
    })
}

fn cbor_text_field<'a>(value: &'a CborValue, key: &str) -> Option<&'a str> {
    let CborValue::Map(entries) = value else {
        return None;
    };
    entries.iter().find_map(|(entry_key, entry_value)| {
        matches!(entry_key, CborValue::Text(entry_key) if entry_key == key)
            .then(|| match entry_value {
                CborValue::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .flatten()
    })
}
