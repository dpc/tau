//! Exercise the configured bridge's real stdio protocol without an external
//! service.

use std::os::unix::net::UnixDatagram;
use std::path::Path;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tau_e2e_tests::DurableSessionSnapshot;
use tau_proto::channel_route::{OutboundInvoke, RouteRequestDestination, RouteRequestReceipt};
use tau_proto::{
    AgentMessageKind, AgentMessageReceived, AgentStarted, PromptMessageClass, PromptOriginator,
    ProviderStopReason, SessionAgentLoaded, ToolCallId, UiPromptSubmitted,
};

use super::*;

const SESSION: &str = "deterministic-e2e-session";
const MAIN: &str = "native-main";
const WORKER: &str = "native-worker";
const INCIDENT: &str = "native-fixture/#incident/thread";
const RESTRICTED: &str = "native-fixture/#restricted/thread";
const PRIVATE: &str = "native-fixture/#private/thread";
const FIRST: &str = "Unsent incident message";
const RETRY: &str = "Explicitly retried incident message";
const DENIED: &str = "Unsent restricted message";
const PRIVATE_BODY: &str = "Private attempt must never leave the worker";
const PURPOSE: &str = "Handle incident updates";

type Error = Box<dyn std::error::Error>;

/// An opted-in native bridge receives exactly the fresh, explicitly retried
/// message; requests, decisions and private addresses never invoke the bridge.
#[test]
fn deterministic_native_route_request_requires_explicit_retry() -> Result<(), Error> {
    let mut main = vec![text("boot native bridge", "bridge startup trigger")];
    main.push(text(
        &format!("native-request:{INCIDENT}"),
        "received incident request",
    ));
    tool(
        &mut main,
        "grant incident",
        "route",
        json!({"operation":"assign","request":format!("native-request:{INCIDENT}"),"purpose":PURPOSE}),
        false,
    );
    main.push(text(
        &format!("native-request:{RESTRICTED}"),
        "received restricted request",
    ));
    tool(
        &mut main,
        "reject restricted",
        "route",
        json!({"operation":"reject","request":format!("native-request:{RESTRICTED}")}),
        false,
    );

    let mut worker = Vec::new();
    for (label, recipient, body, rejected) in [
        ("attempt private", PRIVATE, PRIVATE_BODY, true),
        ("attempt incident", INCIDENT, FIRST, true),
        ("retry incident", INCIDENT, RETRY, false),
        ("attempt restricted", RESTRICTED, DENIED, true),
    ] {
        if label == "retry incident" {
            worker.push(text("route-added", "observed grant"));
        }
        tool(
            &mut worker,
            label,
            "message",
            json!({"recipient_id":recipient,"message":body}),
            rejected,
        );
    }
    worker.push(text("native-rejection", "observed rejection"));

    let scenario = ScenarioV2::new(
        "native-route",
        vec![
            ScenarioLaneV2 {
                ctx_id: "main".into(),
                actions: main,
            },
            ScenarioLaneV2 {
                ctx_id: "worker".into(),
                actions: worker,
            },
        ],
    );
    let fixture = DeterministicFixture::new_session_message(
        "deterministic_native_route_request_requires_explicit_retry",
        &scenario,
        FAKE_PROVIDER,
    )?;
    let ready_path = fixture.runtime_dir().join("native-ready.sock");
    let trace = fixture.root().join("artifacts/native-transport.jsonl");
    let ready = UnixDatagram::bind(&ready_path)?;
    ready.set_read_timeout(Some(Duration::from_secs(10)))?;
    configure(&fixture, &ready_path, &trace)?;
    seed(&fixture)?;

    let socket = fixture
        .runtime_dir()
        .join("tau/harnesses/sockets")
        .join(blake3::hash(SESSION.as_bytes()).to_hex().to_string())
        .with_extension("sock");
    let mut command = cli(&fixture);
    command
        .env("TAU_HARNESS_STATE_DIR", fixture.harness_state_dir())
        .env(
            "TAU_HARNESS_CONFIG_FILE",
            fixture.config_dir().join("harness.yaml"),
        );
    let daemon = spawn_serve(&fixture, &socket, SESSION, command)?;
    let mut ui = connect_session_ui(&socket, &[], Some(SESSION.parse()?))?;
    recv_until_session_replay_complete(&mut ui)?;
    submit(&mut ui, MAIN, "boot native bridge")?;
    wait_turns(&mut ui, &[(MAIN, "bridge startup trigger")])?;
    let mut ack = [0; 5];
    assert_eq!(ready.recv(&mut ack)?, ack.len());
    assert_eq!(&ack, b"ready");
    assert_no_native_action(&trace)?;

    submit(&mut ui, WORKER, "attempt private")?;
    wait_turns(&mut ui, &[(WORKER, "review action complete")])?;
    assert_no_native_action(&trace)?;

    submit(&mut ui, WORKER, "attempt incident")?;
    wait_turns(
        &mut ui,
        &[
            (MAIN, "received incident request"),
            (WORKER, "review action complete"),
        ],
    )?;
    assert_no_native_action(&trace)?;

    submit(&mut ui, MAIN, "grant incident")?;
    wait_turns(
        &mut ui,
        &[(MAIN, "review action complete"), (WORKER, "observed grant")],
    )?;
    assert_no_native_action(&trace)?;

    submit(&mut ui, WORKER, "retry incident")?;
    wait_turns(&mut ui, &[(WORKER, "review action complete")])?;

    submit(&mut ui, WORKER, "attempt restricted")?;
    wait_turns(
        &mut ui,
        &[
            (MAIN, "received restricted request"),
            (WORKER, "review action complete"),
        ],
    )?;
    submit(&mut ui, MAIN, "reject restricted")?;
    wait_turns(
        &mut ui,
        &[
            (MAIN, "review action complete"),
            (WORKER, "observed rejection"),
        ],
    )?;

    drop(ui);
    kill(Pid::from_raw(daemon.pid().try_into()?), Signal::SIGTERM)?;
    daemon.finish()?;
    fixture.assert_consumed()?;
    let snapshot = DurableSessionSnapshot::load(fixture.harness_state_dir(), &SESSION.parse()?)?;
    let generation = assert_receipts(&snapshot)?;
    let native = trace_actions(&trace)?;
    let [(first_kind, invoke), (second_kind, send)] = native.as_slice() else {
        panic!("expected exactly one invocation and one transport send: {native:?}");
    };
    assert_eq!(
        (first_kind.as_str(), second_kind.as_str()),
        ("invoke", "send")
    );
    assert_eq!(invoke, send);
    assert_eq!(invoke.actor.member.agent.as_str(), WORKER);
    assert_eq!(invoke.authority.member.agent.as_str(), MAIN);
    assert_eq!(invoke.assignment, Some(generation));
    assert_eq!(invoke.call_id, ToolCallId::new("retry incident"));
    assert_eq!(invoke.arguments.message.as_deref(), Some(RETRY));
    Ok(())
}

fn configure(fixture: &DeterministicFixture, ready: &Path, trace: &Path) -> Result<(), Error> {
    let path = fixture.config_dir().join("harness.yaml");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    config["create_main_on_serve"] = json!(true);
    let roles = &mut config["agents"]["role_groups"]["e2e"]["roles"];
    roles["deterministic-main"]["main_priority"] = json!(10);
    roles["deterministic-main"]["tools"] = json!(["message", "route", "fixture_native_send"]);
    roles["deterministic-worker"]["tools"] = json!(["message", "fixture_native_send"]);
    config["extensions"]["native-fixture"] = json!({
        "command": [env!("CARGO_BIN_EXE_tau-e2e-native-bridge")],
        "role": "tool",
        "require": true,
        "cwd": fixture.root().join("artifacts"),
        "config": {"session":SESSION,"main":MAIN,"ready":ready,"trace":trace},
    });
    std::fs::write(path, serde_json::to_vec_pretty(&config)?)?;
    Ok(())
}

fn seed(fixture: &DeterministicFixture) -> Result<(), Error> {
    let mut sessions =
        tau_core::SessionStore::open_fixture(fixture.harness_state_dir().join("sessions"))?;
    let mut agents =
        tau_core::AgentStore::open_fixture(fixture.harness_state_dir().join("agents"))?;
    agents.bind_trace_origin(SESSION.parse()?, &fixture.root().canonicalize()?);
    sessions.record_session_meta(SESSION)?;
    for (agent, role) in [
        (MAIN, "deterministic-main"),
        (WORKER, "deterministic-worker"),
    ] {
        agents.append_agent_event(
            agent,
            None,
            Event::AgentStarted(AgentStarted {
                creator: Some(tau_proto::AgentCreator::default()),
                agent_id: agent.parse()?,
                parent_agent: None,
                role: role.into(),
                display_name: None,
                metadata: vec![],
                ephemeral: false,
            }),
        )?;
        sessions.append_session_event(
            SESSION,
            None,
            Event::SessionAgentLoaded(SessionAgentLoaded {
                main: agent == MAIN,
                session_id: SESSION.parse()?,
                agent_id: agent.parse()?,
                agent_initialization_id: format!("init-{agent}").parse()?,
                ephemeral: false,
            }),
        )?;
    }
    Ok(())
}

fn text(user: &str, response: &str) -> ScenarioActionV2 {
    ScenarioActionV2::Text {
        user_text: user.into(),
        response: response.into(),
    }
}

fn tool(
    actions: &mut Vec<ScenarioActionV2>,
    label: &str,
    tool: &str,
    arguments: Value,
    rejected: bool,
) {
    let call_id = ToolCallId::new(label);
    actions.extend([
        ScenarioActionV2::PeerTool {
            user_text: label.into(),
            call_id: call_id.clone(),
            tool: tool.into(),
            arguments,
            generation_from_offer: None,
        },
        ScenarioActionV2::PeerToolResult { call_id, rejected },
    ]);
}

fn submit(ui: &mut SocketPeer, agent: &str, label: &str) -> Result<(), Error> {
    ui.send(&HarnessInputMessage::emit(Event::UiPromptSubmitted(
        UiPromptSubmitted {
            delivery_delay: None,
            literal: false,
            session_id: SESSION.parse()?,
            text: label.into(),
            agent_id: agent.parse()?,
            message_class: PromptMessageClass::User,
            originator: PromptOriginator::User,
            ctx_id: Some(if agent == MAIN { "main" } else { "worker" }.into()),
        },
    )))?;
    Ok(())
}

fn wait_turns(ui: &mut SocketPeer, expected: &[(&str, &str)]) -> Result<(), Error> {
    let mut pending = expected.to_vec();
    let mut finishing = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pending.is_empty() || !finishing.is_empty() {
        use tau_proto::ContentPart;
        let observed = recv_observed_before(ui, deadline)
            .map_err(|error| format!("{error}; pending={pending:?}, finishing={finishing:?}"))?;
        if observed.replay {
            continue;
        }
        match observed.event {
            Event::ProviderResponseFinished(done)
                if done.stop_reason == ProviderStopReason::EndTurn =>
            {
                if let Some(index) = pending.iter().position(|(agent, reply)| {
                    done.agent_id.as_str() == *agent
                        && done.output_items.iter().any(|item| {
                            matches!(item, ContextItem::Message(message)
                                if message.content.iter().any(|part| matches!(part,
                                    ContentPart::Text {text} if text == reply)))
                        })
                }) {
                    finishing.push(pending.swap_remove(index).0);
                }
            }
            Event::AgentStatsUpdated(stats)
                if stats.runtime_state == AgentRuntimeState::Idle && stats.tools.in_flight == 0 =>
            {
                finishing.retain(|agent| *agent != stats.agent_id.as_str());
            }
            Event::ExtensionExited(exited) => {
                return Err(format!("extension exited during {expected:?}: {exited:?}").into());
            }
            _ => {}
        }
    }
    Ok(())
}

fn trace_actions(path: &Path) -> Result<Vec<(String, OutboundInvoke)>, Error> {
    let mut actions = Vec::new();
    let mut offers = 0;
    for line in std::fs::read_to_string(path)?.lines() {
        let record: Value = serde_json::from_str(line)?;
        match record["kind"].as_str() {
            Some("offer") => offers += 1,
            Some(kind @ ("invoke" | "send")) => {
                actions.push((
                    kind.to_owned(),
                    serde_json::from_value(record["detail"].clone())?,
                ));
            }
            _ => panic!("unexpected native fixture record: {record}"),
        }
    }
    assert_eq!(offers, 3);
    Ok(actions)
}

fn assert_no_native_action(trace: &Path) -> Result<(), Error> {
    let actions = trace_actions(trace)?;
    assert!(actions.is_empty(), "unexpected native work: {actions:?}");
    Ok(())
}

fn assert_receipts(snapshot: &DurableSessionSnapshot) -> Result<tau_proto::ObservationId, Error> {
    let receipts = |agent: &str| -> Result<Vec<&AgentMessageReceived>, Error> {
        let id: AgentId = agent.parse()?;
        Ok(snapshot.agent_events[&id]
            .iter()
            .filter_map(|record| match &record.event {
                Event::AgentMessageReceived(received) if received.route_request.is_some() => {
                    Some(received)
                }
                _ => None,
            })
            .collect())
    };
    let main = receipts(MAIN)?;
    let worker = receipts(WORKER)?;
    let [incident, restricted] = main.as_slice() else {
        panic!("expected just the two opted-in requests: {main:?}");
    };
    let [grant, reject] = worker.as_slice() else {
        panic!("expected just the grant and rejection: {worker:?}");
    };
    for (received, expected_locator, body) in [
        (incident, INCIDENT, FIRST),
        (restricted, RESTRICTED, DENIED),
    ] {
        assert_eq!(received.sender_id.as_str(), WORKER);
        assert_eq!(received.recipient_id.as_str(), MAIN);
        assert!(
            received
                .message
                .body()
                .contains("My message was not delivered")
        );
        assert!(received.message.body().ends_with(body));
        let Some(RouteRequestReceipt::Requested { request }) = received.route_request.as_deref()
        else {
            panic!("unexpected main receipt: {received:?}");
        };
        let RouteRequestDestination::Native { resource, .. } = &request.destination else {
            panic!("expected the bridge's exact native resource");
        };
        assert_eq!(resource.locator.as_str(), expected_locator);
    }
    for (decision, incoming) in [(grant, incident), (reject, restricted)] {
        assert_eq!(decision.sender_id.as_str(), MAIN);
        assert_eq!(decision.recipient_id.as_str(), WORKER);
        let Some(RouteRequestReceipt::Requested { request }) = incoming.route_request.as_deref()
        else {
            unreachable!()
        };
        assert!(matches!(decision.route_request.as_deref(),
            Some(RouteRequestReceipt::Decided {request: id, owner, worker, ..})
                if *id == request.id && *owner == request.owner && *worker == request.worker));
        assert!(!decision.message.body().contains(FIRST));
        assert!(!decision.message.body().contains(DENIED));
    }
    let Some(RouteRequestReceipt::Decided {
        granted: Some(generation),
        ..
    }) = grant.route_request.as_deref()
    else {
        panic!("missing grant generation: {grant:?}");
    };
    assert_eq!(grant.kind, AgentMessageKind::RouteAssignment(*generation));
    assert!(grant.message.body().contains(PURPOSE));
    assert!(
        grant
            .message
            .body()
            .contains("original message was not delivered")
    );
    assert!(matches!(
        reject.route_request.as_deref(),
        Some(RouteRequestReceipt::Decided { granted: None, .. })
    ));
    assert!(
        reject
            .message
            .body()
            .contains("The message was not delivered")
    );

    let worker_id: AgentId = WORKER.parse()?;
    for label in ["attempt incident", "attempt restricted"] {
        let call_id = ToolCallId::new(label);
        let errors = snapshot.agent_events[&worker_id]
            .iter()
            .filter_map(|record| match &record.event {
                Event::ProviderToolError(error) if error.call_id == call_id => Some(error),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [error] = errors.as_slice() else {
            panic!("expected one worker error for {label}: {errors:?}");
        };
        assert!(error.message.contains("Message not delivered"));
        assert!(error.message.contains("was notified to approve or reject"));
        assert!(error.message.contains("you can retry"));
    }
    Ok(*generation)
}
