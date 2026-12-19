//! Session binding must precede membership and the replay boundary.

use tau_proto::{EventName, SessionStartReason};

use super::*;
use crate::event::{HarnessCommand, ShutdownCause};

type Sink = Arc<Mutex<Vec<RoutedFrame>>>;

fn ready(h: &mut Harness, name: &str) -> Sink {
    let sink = connect_handshaking_tool(h, name);
    input(
        h,
        name,
        HarnessInputMessage::Ready(tau_proto::Ready { message: None }),
    );
    sink
}

fn input(h: &mut Harness, name: &str, message: HarnessInputMessage) {
    h.handle_extension_message(&crate::test_connection_id(name), message)
        .expect("tool input");
}

fn subscription(history: bool, live: bool) -> HarnessInputMessage {
    let selectors = |start: bool| {
        let mut selectors = vec![EventSelector::Exact(EventName::SESSION_AGENT_LOADED)];
        if start {
            selectors.push(EventSelector::Exact(EventName::SESSION_STARTED));
        }
        selectors
    };
    HarnessInputMessage::Subscribe(Subscribe {
        historical_selectors: selectors(history),
        live_selectors: selectors(live),
    })
}

fn provider(h: &mut Harness, name: &str) {
    ready(h, name);
    input(h, name, subscription(true, true));
    input(
        h,
        name,
        HarnessInputMessage::emit(Event::ExtensionSessionContextProviderRegister(
            tau_proto::ExtensionSessionContextProviderRegister {},
        )),
    );
}

fn settle(h: &Harness) -> HarnessInputMessage {
    HarnessInputMessage::emit(Event::ExtensionSessionContextReady(
        tau_proto::ExtensionSessionContextReady {
            session_id: h.session_runtime.current_session_id.clone(),
        },
    ))
}

fn intercept(h: &mut Harness, name: &str, priority: i64) {
    input(
        h,
        name,
        HarnessInputMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(EventName::SESSION_STARTED)],
            priority: InterceptionPriority::new(priority),
        }),
    );
}

fn pass() -> HarnessInputMessage {
    HarnessInputMessage::InterceptReply(InterceptReply {
        action: InterceptAction::Pass(None),
    })
}

fn queued(name: &str, message: HarnessInputMessage) -> HarnessEvent {
    HarnessEvent::from_connection_for_test(crate::test_connection_id(name), message)
}

fn disconnected(name: &str) -> HarnessEvent {
    HarnessEvent::Disconnected {
        connection_id: crate::test_connection_id(name),
    }
}

fn fresh(dir: &Path) -> Harness {
    let mut h = quiet_provider_harness(dir).expect("harness");
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .remove(&h.session_runtime.current_session_id);
    h
}

fn start(h: &mut Harness) {
    h.start_session_init(
        h.session_runtime.current_session_id.clone(),
        SessionStartReason::Initial,
    );
}

fn frames(sink: &Sink, h: &Harness) -> Vec<&'static str> {
    sink.lock()
        .expect("sink")
        .iter()
        .filter_map(|frame| {
            let HarnessOutputMessage::Deliver(d) = &frame.frame else {
                return None;
            };
            Some(match d.event() {
                Event::SessionStarted(started) => {
                    assert_eq!(started.session_id, h.session_runtime.current_session_id);
                    assert_eq!(
                        started.reason,
                        h.session_runtime.current_session_start_reason
                    );
                    if d.is_replay() { "snapshot" } else { "start" }
                }
                Event::SessionAgentLoaded(_) => {
                    if d.is_replay() {
                        "restored"
                    } else {
                        "load"
                    }
                }
                Event::SessionReplayComplete(_) => {
                    assert!(!d.is_replay());
                    "complete"
                }
                _ => return None,
            })
        })
        .collect()
}

#[test]
fn binding_precedes_live_main_even_for_held_and_late_peers() {
    let td = TempDir::new().expect("tempdir");
    let mut h = fresh(td.path());
    configure_main_role(&mut h, "engineer");
    provider(&mut h, "provider-tool");
    let early = ready(&mut h, "early");
    input(&mut h, "early", subscription(true, true));
    let mut mixed = subscription(true, false);
    if let HarnessInputMessage::Subscribe(sub) = &mut mixed {
        sub.historical_selectors = vec![EventSelector::Exact(EventName::SESSION_STARTED)];
    }
    let historical = ready(&mut h, "historical");
    input(&mut h, "historical", mixed.clone());
    let [ui, both] =
        [("ui", mixed), ("both", subscription(true, true))].map(|(name, subscribe)| {
            let sink = connect_test_client(&mut h, name, tau_proto::ClientKind::Ui);
            let id = crate::test_connection_id(name);
            h.handle_client_message_disposition(&id, HarnessInputMessage::UiEnsureMainAgent)
                .expect("main");
            h.handle_client_message_disposition(&id, subscribe)
                .expect("subscribe");
            assert!(h.ui_runtime.main_demand_clients.contains_key(&id));
            sink
        });
    start(&mut h);
    input(&mut h, "early", subscription(true, true));
    let late = ready(&mut h, "late");
    input(&mut h, "late", subscription(true, true));
    let empty = ready(&mut h, "empty");
    input(
        &mut h,
        "empty",
        HarnessInputMessage::Subscribe(Subscribe {
            historical_selectors: vec![],
            live_selectors: vec![EventSelector::Exact(EventName::SESSION_STARTED)],
        }),
    );
    assert_eq!(frames(&late, &h), ["snapshot"]);
    let ack = settle(&h);
    input(&mut h, "provider-tool", ack);
    assert!(frames(&empty, &h).is_empty());
    assert_eq!(
        frames(&late, &h),
        ["snapshot", "load", "restored", "complete"]
    );
    for sink in [ui, historical] {
        assert_eq!(frames(&sink, &h), ["snapshot", "load", "complete"]);
    }
    for sink in [both, early.clone()] {
        assert_eq!(frames(&sink, &h), ["start", "load", "restored", "complete"]);
    }
    early.lock().expect("sink").clear();
    input(&mut h, "early", subscription(true, true));
    drive_harness_until_history_complete(&mut h);
    assert_eq!(frames(&early, &h), ["snapshot", "restored", "complete"]);
    h.shutdown().expect("shutdown");
}

#[test]
fn resumed_binding_before_replayed_membership() {
    for parked in [true, false] {
        let td = TempDir::new().expect("tempdir");
        let sp = td.path().join("state");
        {
            let mut h = echo_harness_for("s1", &sp).expect("seed");
            h.config.selected_model = Some("test/model".into());
            h.send_user_message("s1", "before resume", None)
                .expect("seed message");
            h.shutdown().expect("shutdown");
        }
        wait_for_session_unlock(&sp, "s1");
        let slot = Arc::new(Mutex::new(None));
        let output = slot.clone();
        let mut h = quiet_provider_harness_for_with_start_reason_storage_mode_and_hook(
            "s1",
            &sp,
            SessionStartReason::Resume,
            crate::HarnessStorageMode::Durable,
            Some(Box::new(move |h| {
                let early = ready(h, "early");
                input(h, "early", subscription(true, true));
                let late = ready(h, "late");
                let unrelated = ready(h, "unrelated");
                if parked {
                    ready(h, "gate");
                    intercept(h, "gate", 0);
                    h.runtime_io.tx.send(queued("gate", pass())).expect("pass");
                } else {
                    provider(h, "provider-tool");
                    for (name, message) in [
                        ("late", subscription(true, true)),
                        ("unrelated", subscription(false, true)),
                        ("early", subscription(true, true)),
                        ("provider-tool", settle(h)),
                    ] {
                        h.runtime_io.tx.send(queued(name, message)).expect("queue");
                    }
                }
                *output.lock().expect("output") = Some((early, late, unrelated));
            })),
        )
        .expect("resume");
        let (early, late, unrelated) = slot.lock().expect("slot").take().expect("sinks");
        assert_eq!(
            frames(&early, &h),
            ["start", "load", "restored", "complete"]
        );
        if !parked {
            assert_eq!(
                frames(&late, &h),
                ["snapshot", "load", "restored", "complete"]
            );
            assert_eq!(frames(&unrelated, &h), ["load", "restored", "complete"]);
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn binding_uses_actual_commit_recipients() {
    let td = TempDir::new().expect("tempdir");
    let mut h = fresh(td.path());
    provider(&mut h, "provider-tool");
    ready(&mut h, "first");
    intercept(&mut h, "first", 0);
    ready(&mut h, "gate");
    intercept(&mut h, "gate", 1);
    start(&mut h);
    input(&mut h, "first", pass());
    let late = ready(&mut h, "late");
    input(&mut h, "late", subscription(true, true));
    assert!(frames(&late, &h).is_empty());
    input(&mut h, "gate", pass());
    assert_eq!(frames(&late, &h), ["start"]);
    let ack = settle(&h);
    input(&mut h, "provider-tool", ack);
    assert_eq!(frames(&late, &h), ["start", "complete"]);
    h.shutdown().expect("shutdown");
}

#[test]
fn last_provider_disconnect_cannot_release_a_parked_binding() {
    for chain in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = fresh(td.path());
        provider(&mut h, "first");
        if chain {
            intercept(&mut h, "first", 0);
        }
        ready(&mut h, "second");
        intercept(&mut h, "second", 1);
        let sink = ready(&mut h, "early");
        input(&mut h, "early", subscription(true, true));
        start(&mut h);
        h.handle_startup_disconnect(&crate::test_connection_id("first"))
            .expect("disconnect");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        assert!(!h.session_initialized(&h.session_runtime.current_session_id));
        assert!(frames(&sink, &h).is_empty());
        input(&mut h, "second", pass());
        assert_eq!(frames(&sink, &h), ["start", "complete"]);
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn parked_binding_only_times_out_outstanding_providers() {
    let unrelated = || HarnessEvent::SupervisedWriterCleanupComplete {
        connection_id: crate::test_connection_id("other"),
    };
    let release = || queued("gate", pass());
    for (with_provider, events, expected) in [
        (false, vec![unrelated(), release()], "success"),
        (
            true,
            vec![disconnected("provider-tool"), release()],
            "success",
        ),
        (
            true,
            vec![disconnected("provider-tool"), disconnected("gate")],
            "success",
        ),
        (true, vec![unrelated()], "timeout"),
        (
            false,
            vec![
                HarnessEvent::Command(HarnessCommand::Shutdown(ShutdownCause::ExternalSignal)),
                release(),
            ],
            "shutdown",
        ),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = fresh(td.path());
        if with_provider {
            provider(&mut h, "provider-tool");
        }
        ready(&mut h, "gate");
        intercept(&mut h, "gate", 0);
        start(&mut h);
        assert!(!h.session_initialized(&h.session_runtime.current_session_id));
        assert!(
            h.prompt_coordination
                .context_discovery
                .pending_agents
                .is_empty()
        );
        let (tx, rx) = mpsc::channel();
        h.runtime_io.rx = rx;
        for event in events {
            tx.send(event).expect("queue");
        }
        drop(tx);
        let result =
            h.wait_for_session_init_with_deadline(SessionInitDeadline::for_test(Instant::now()));
        match expected {
            "success" => {
                result.expect("commit");
                assert!(h.runtime_io.publication.pending_intercept.is_none());
            }
            "timeout" => assert!(matches!(result, Err(HarnessError::SessionInitTimeout))),
            _ => assert!(
                matches!(result, Err(HarnessError::Participant(ref msg)) if msg.contains("shutdown"))
            ),
        }
        h.abort_startup();
    }
}
