//! End-to-end runtime-loop checks of the opt-in inactivity policy.

use tau_proto::{ActivityLeaseAction, ActivityLeaseOutcome, CustomEvent, ExtActivityLeaseRequest};

use super::super::RuntimeEventWait;
use super::lifecycle::connect_socket_ui;
use super::*;
use crate::event::{HarnessCommand, ShutdownCause};

/// Generic extension work survives UI detach and an expired idle deadline, but
/// explicit shutdown still wins. Releasing the hold starts a fresh idle window.
#[test]
fn extension_activity_lease_defers_only_idle_shutdown() {
    let td = TempDir::new().expect("tempdir");
    let mut harness = echo_harness(td.path().join("state")).expect("start");
    connect_ready_configured_extension(
        &mut harness,
        "worker",
        "worker",
        tau_proto::ClientKind::Tool,
    );
    let (ui, _client) = connect_socket_ui(&mut harness);
    harness
        .config
        .accepted_harness_settings
        .session_idle_shutdown = Some("1s".parse().expect("duration"));
    harness.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
    let owner = crate::test_connection_id("worker");
    let mut request = tau_proto::ExtActivityLeaseRequest {
        session_id: harness.session_runtime.current_session_id.clone(),
        operation_id: "opaque-work".to_owned(),
        action: tau_proto::ActivityLeaseAction::Acquire,
    };
    harness
        .handle_extension_event_inner(&owner, Event::ExtActivityLeaseRequest(request.clone()))
        .expect("acquire");
    harness.handle_disconnect(&ui);
    harness.runtime_io.idle_session.checkpoint(
        Instant::now() - Duration::from_secs(2),
        false,
        true,
    );
    harness
        .runtime_io
        .tx
        .send(HarnessEvent::Command(HarnessCommand::Shutdown(
            ShutdownCause::ExternalSignal,
        )))
        .expect("signal");
    harness.run_event_loop(None).expect("explicit shutdown");
    assert_eq!(harness.runtime_io.idle_session.deadline(), None);
    assert_eq!(
        harness.ui_runtime.shutdown_cause,
        Some(ShutdownCause::ExternalSignal)
    );
    request.action = tau_proto::ActivityLeaseAction::Release;
    harness
        .handle_extension_event_inner(&owner, Event::ExtActivityLeaseRequest(request))
        .expect("release");
    harness
        .runtime_io
        .tx
        .send(HarnessEvent::Command(HarnessCommand::Shutdown(
            ShutdownCause::ExternalSignal,
        )))
        .expect("signal");
    let before = Instant::now();
    harness
        .run_event_loop(None)
        .expect("checkpoint released hold");
    assert!(
        harness
            .runtime_io
            .idle_session
            .deadline()
            .expect("idle again")
            >= before + Duration::from_secs(1)
    );
    harness.shutdown().expect("shutdown");
}

/// Acquisition and settlement in one deferred-publication drain still earn a
/// fresh idle window. Requests that never establish a hold leave it unchanged.
#[test]
fn batched_activity_lease_settlement_starts_new_idle_window() {
    let td = TempDir::new().expect("tempdir");
    let mut harness = echo_harness(td.path().join("state")).expect("start");
    let owner = crate::test_connection_id("worker");
    connect_ready_configured_extension(
        &mut harness,
        "worker",
        "worker",
        tau_proto::ClientKind::Tool,
    );
    let interceptor = crate::test_connection_id("interceptor");
    connect_test_tool(&mut harness, "interceptor");
    let event_name: tau_proto::EventName = "worker.parked".parse().expect("custom event name");
    harness
        .handle_extension_message(
            &interceptor,
            HarnessInputMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(event_name.clone())],
                priority: InterceptionPriority::new(0),
            }),
        )
        .expect("intercept custom event");
    let session_id = harness.session_runtime.current_session_id.clone();
    let parked = Event::ExtensionEvent(
        CustomEvent::try_new(event_name, Some(session_id.clone()), CborValue::Null)
            .expect("custom event"),
    );
    harness
        .handle_extension_event_inner(&owner, parked.clone())
        .expect("park publication");

    let idle_limit = Duration::from_secs(1);
    harness
        .config
        .accepted_harness_settings
        .session_idle_shutdown = Some("1s".parse().expect("duration"));
    let expire_idle_window = |harness: &mut Harness| {
        harness.runtime_io.idle_session = IdleSession::new(Some(idle_limit));
        harness
            .runtime_io
            .idle_session
            .checkpoint(Instant::now() - idle_limit * 2, false, true);
        harness.runtime_io.idle_session.deadline()
    };
    let original_deadline = expire_idle_window(&mut harness);
    let request = |operation_id: &str, action| {
        Event::ExtActivityLeaseRequest(ExtActivityLeaseRequest {
            session_id: session_id.clone(),
            operation_id: operation_id.to_owned(),
            action,
        })
    };
    for action in [ActivityLeaseAction::Acquire, ActivityLeaseAction::Release] {
        harness
            .handle_extension_event_inner(&owner, request("job", action))
            .expect("queue lease request");
    }
    let events = event_log_events(&harness);
    assert!(!events.contains(&parked));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::ExtActivityLeaseResult(_)))
    );
    assert!(harness.extensions.activity_leases.is_empty());
    assert_eq!(
        harness.runtime_io.idle_session.deadline(),
        original_deadline
    );

    harness
        .runtime_io
        .tx
        .send(HarnessEvent::from_connection_for_test(
            interceptor,
            HarnessInputMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            }),
        ))
        .expect("resume publication");
    let run_queued_events = |harness: &mut Harness| {
        harness
            .runtime_io
            .tx
            .send(HarnessEvent::Command(HarnessCommand::Shutdown(
                ShutdownCause::ExternalSignal,
            )))
            .expect("bound runtime loop");
        harness.run_event_loop(None).expect("process queued events");
    };
    let before = Instant::now();
    run_queued_events(&mut harness);
    let outcomes: Vec<_> = event_log_events(&harness)
        .into_iter()
        .filter_map(|event| match event {
            Event::ExtActivityLeaseResult(result) if result.operation_id == "job" => {
                Some((result.action, result.outcome))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            (ActivityLeaseAction::Acquire, ActivityLeaseOutcome::Acquired),
            (ActivityLeaseAction::Release, ActivityLeaseOutcome::Released),
        ]
    );
    assert!(!harness.extensions.activity_leases[&owner].is_busy());
    assert!(
        harness
            .runtime_io
            .idle_session
            .deadline()
            .expect("fresh idle window")
            >= before + idle_limit
    );

    let expired_deadline = expire_idle_window(&mut harness);
    for (operation_id, action) in [
        ("unknown", ActivityLeaseAction::Release),
        ("job", ActivityLeaseAction::Acquire),
    ] {
        harness
            .runtime_io
            .tx
            .send(HarnessEvent::from_connection_for_test(
                owner.clone(),
                HarnessInputMessage::emit(request(operation_id, action)),
            ))
            .expect("queue request that establishes no hold");
        run_queued_events(&mut harness);
        assert_eq!(harness.runtime_io.idle_session.deadline(), expired_deadline);
    }
    let outcomes: Vec<_> = event_log_events(&harness)
        .into_iter()
        .filter_map(|event| match event {
            Event::ExtActivityLeaseResult(result) => Some(result.outcome),
            _ => None,
        })
        .collect();
    assert!(matches!(
        outcomes.as_slice(),
        [
            ActivityLeaseOutcome::Acquired,
            ActivityLeaseOutcome::Released,
            ActivityLeaseOutcome::Released,
            ActivityLeaseOutcome::Rejected { .. },
        ]
    ));
    harness.shutdown().expect("shutdown");
}

/// Work cannot expire an idle window, and completion starts a fresh full
/// window.
#[test]
fn work_completion_starts_new_window() {
    let mut clock = IdleSession::new(Some(Duration::from_secs(10)));
    let start = clock.deadline().expect("configured deadline") - Duration::from_secs(10);
    clock.checkpoint(start + Duration::from_secs(11), true, false);
    assert_eq!(clock.deadline(), None);
    clock.checkpoint(start + Duration::from_secs(20), false, false);
    assert_eq!(clock.deadline(), Some(start + Duration::from_secs(30)));
}

/// Passive checkpoints cannot prolong the configured inactivity window.
#[test]
fn passive_poll_does_not_reset_window() {
    let mut clock = IdleSession::new(Some(Duration::from_secs(10)));
    let start = clock.deadline().expect("configured deadline") - Duration::from_secs(10);
    clock.checkpoint(start + Duration::from_secs(9), false, false);
    assert_eq!(clock.deadline(), Some(start + Duration::from_secs(10)));
    clock.checkpoint(start + Duration::from_secs(9), false, true);
    assert_eq!(clock.deadline(), Some(start + Duration::from_secs(19)));
}

/// An expired idle session exits the serve loop and uses canonical shutdown.
#[test]
fn expired_idle_session_exits_without_a_client() {
    let td = TempDir::new().expect("tempdir");
    let mut harness = echo_harness(td.path().join("state")).expect("start");
    harness
        .config
        .accepted_harness_settings
        .session_idle_shutdown = Some("1s".parse().expect("positive duration"));
    harness.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
    harness.runtime_io.idle_session.checkpoint(
        Instant::now() - Duration::from_secs(2),
        false,
        true,
    );

    harness.run_event_loop(None).expect("idle loop exits");
    harness.shutdown().expect("canonical shutdown");
    assert!(harness.session_runtime.shutdown_published);
}

/// A queued authenticated prompt at an expired cutoff is admitted before the
/// idle shutdown decision and remains durable.
#[test]
fn queued_prompt_wins_at_idle_deadline() {
    let td = TempDir::new().expect("tempdir");
    let mut harness = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut harness);
    let agent_id = durable_agent_id_for_conversation(&harness, &cid);
    let (ui, _client) = connect_socket_ui(&mut harness);
    harness
        .config
        .accepted_harness_settings
        .session_idle_shutdown = Some("1s".parse().expect("positive duration"));
    harness.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
    harness.runtime_io.idle_session.checkpoint(
        Instant::now() - Duration::from_secs(2),
        false,
        true,
    );
    harness
        .runtime_io
        .tx
        .send(HarnessEvent::from_connection_for_test(
            ui,
            HarnessInputMessage::emit(Event::UiPromptSubmitted(tau_proto::UiPromptSubmitted {
                response_schema: None,
                delivery_delay: None,
                literal: true,
                session_id: harness.session_runtime.current_session_id.clone(),
                text: "queued at cutoff".to_owned(),
                message_class: tau_proto::PromptMessageClass::User,
                originator: tau_proto::PromptOriginator::User,
                agent_id: agent_id.clone(),
                ctx_id: Some("idle-cutoff-prompt".to_owned()),
            })),
        ))
        .expect("queue authenticated prompt");
    harness
        .runtime_io
        .tx
        .send(HarnessEvent::Command(HarnessCommand::Shutdown(
            ShutdownCause::ExternalSignal,
        )))
        .expect("end loop after prompt");

    harness.run_event_loop(None).expect("signal exits loop");
    assert!(
        harness
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("agent transcript")
            .iter()
            .any(|record| matches!(
                &record.event,
                Event::AgentPromptSubmitted(prompt) if prompt.text == "queued at cutoff"
            )),
        "queued prompt must be accepted rather than lost at the cutoff"
    );
    assert_eq!(
        harness.ui_runtime.shutdown_cause,
        Some(ShutdownCause::ExternalSignal)
    );
    harness.shutdown().expect("shutdown");
}

/// An authenticated non-tool UI action renews the idle window even when it
/// does not start an in-flight agent turn.
#[test]
fn accepted_ui_action_renews_idle_window() {
    let td = TempDir::new().expect("tempdir");
    let mut harness = echo_harness(td.path().join("state")).expect("start");
    let (ui, _client) = connect_socket_ui(&mut harness);
    harness
        .config
        .accepted_harness_settings
        .session_idle_shutdown = Some("1s".parse().expect("positive duration"));
    harness.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
    harness.runtime_io.idle_session.checkpoint(
        Instant::now() - Duration::from_secs(2),
        false,
        true,
    );
    harness
        .runtime_io
        .tx
        .send(HarnessEvent::from_connection_for_test(
            ui,
            HarnessInputMessage::emit(Event::UiRoleSelect(tau_proto::UiRoleSelect {
                role: harness.config.selected_role.clone(),
            })),
        ))
        .expect("queue UI action");
    harness
        .runtime_io
        .tx
        .send(HarnessEvent::Command(HarnessCommand::Shutdown(
            ShutdownCause::ExternalSignal,
        )))
        .expect("end loop after action");

    let before_run = Instant::now();
    harness.run_event_loop(None).expect("signal exits loop");
    assert!(
        harness
            .runtime_io
            .idle_session
            .deadline()
            .expect("idle deadline")
            >= before_run + Duration::from_secs(1),
        "accepted UI action starts a fresh idle window"
    );
    harness.shutdown().expect("shutdown");
}

/// A passive status poll may be served but cannot renew an expired idle
/// window, even when an attached UI sent the request.
#[test]
fn passive_poll_does_not_renew_runtime_idle_window() {
    let td = TempDir::new().expect("tempdir");
    let mut harness = echo_harness(td.path().join("state")).expect("start");
    let (ui, mut client) = connect_socket_ui(&mut harness);
    harness
        .config
        .accepted_harness_settings
        .session_idle_shutdown = Some("1s".parse().expect("positive duration"));
    harness.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
    harness.runtime_io.idle_session.checkpoint(
        Instant::now() - Duration::from_secs(2),
        false,
        true,
    );
    let original_deadline = harness.runtime_io.idle_session.deadline();
    harness
        .runtime_io
        .tx
        .send(HarnessEvent::from_connection_for_test(
            ui,
            HarnessInputMessage::GetCurrentSession(tau_proto::GetCurrentSession {
                request_id: "idle-poll".to_owned(),
            }),
        ))
        .expect("queue passive poll");

    harness
        .run_event_loop(None)
        .expect("idle shutdown after poll");
    let served_poll = (0..16).any(|_| {
        matches!(
            client.read_message().expect("read UI response"),
            Some(HarnessOutputMessage::CurrentSessionResult(result))
                if result.request_id == "idle-poll"
        )
    });
    assert!(
        served_poll,
        "passive poll must be handled before idle shutdown"
    );
    assert_eq!(harness.ui_runtime.shutdown_cause, None);
    assert_eq!(
        harness.runtime_io.idle_session.deadline(),
        original_deadline,
        "passive request must not prolong the window"
    );
    harness.shutdown().expect("shutdown");
}

/// Even after the wall time elapses, accepted in-flight work prevents idle
/// teardown until the tool completes or times out.
#[test]
fn accepted_agent_work_defers_idle_shutdown() {
    let td = TempDir::new().expect("tempdir");
    let mut harness = echo_harness(td.path().join("state")).expect("start");
    harness
        .config
        .accepted_harness_settings
        .session_idle_shutdown = Some("1s".parse().expect("positive duration"));
    harness.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
    harness.runtime_io.idle_session.checkpoint(
        Instant::now() - Duration::from_secs(2),
        false,
        true,
    );
    let agent = harness.create_durable_user_agent(
        harness.session_runtime.current_session_id.clone(),
        &harness.config.selected_role.clone(),
    );
    harness
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&agent)
        .expect("loaded agent")
        .execution
        .tools_in_flight = 1;
    harness
        .runtime_io
        .tx
        .send(HarnessEvent::Command(HarnessCommand::Shutdown(
            ShutdownCause::ExternalSignal,
        )))
        .expect("queue signal while agent is working");

    harness.run_event_loop(None).expect("signal exits loop");
    assert_eq!(harness.runtime_io.idle_session.deadline(), None);
    assert_eq!(
        harness.ui_runtime.shutdown_cause,
        Some(ShutdownCause::ExternalSignal)
    );
    harness.shutdown().expect("shutdown");
}

/// Work postpones packing. A new prompt after quiescence projects the exact
/// selected assistant history and keeps it materialized on reuse.
#[test]
fn idle_transcript_wakes_on_provider_projection() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("first".to_owned()))
        .expect("dispatch");
    let first = read_nth_prompt_created(&h, 0);
    let text = "large answer 🦀\r\n".repeat(1024);
    h.handle_provider_response_finished(dispatch::provider_text_response(
        &first.agent_prompt_id,
        first.agent_id.clone(),
        &text,
    ))
    .expect("answer");
    let packed = |h: &Harness| {
        h.session_runtime
            .agent_store
            .agent(first.agent_id.as_str())
            .expect("tree")
            .all_entries()
            .find_map(|entry| match entry {
                tau_core::AgentEntry::AssistantResponse { output_items, .. } => {
                    Some(output_items.is_packed())
                }
                _ => None,
            })
            .expect("assistant")
    };
    let hour = Duration::from_secs(3600);
    let start = Instant::now() - hour * 3;
    h.maintain_idle_transcripts(start);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("loaded")
        .execution
        .tools_in_flight = 1;
    h.maintain_idle_transcripts(start + hour);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("loaded")
        .execution
        .tools_in_flight = 0;
    h.maintain_idle_transcripts(start + hour * 2);
    h.maintain_idle_transcripts(start + hour * 2 + Duration::from_secs(900));
    assert!(!packed(&h));
    // The maintenance deadline is due but admitted ingress still wins.
    h.runtime_io.transcripts.next = Instant::now();
    let marker = crate::test_connection_id("queued-before-maintenance");
    h.runtime_io
        .tx
        .send(HarnessEvent::Disconnected {
            connection_id: marker.clone(),
        })
        .expect("ingress");
    let mut received = false;
    for _ in 0..128 {
        match h.next_runtime_event() {
            RuntimeEventWait::Event(HarnessEvent::Disconnected { connection_id })
                if connection_id == marker =>
            {
                assert!(!packed(&h));
                received = true;
            }
            RuntimeEventWait::Event(event) => {
                h.handle_runtime_event(event, &mut 0).expect("runtime")
            }
            RuntimeEventWait::DeadlineElapsed => break,
            RuntimeEventWait::Disconnected => panic!("disconnected"),
        }
    }
    assert!(received);
    assert!(packed(&h));
    for ui in ["late-1", "late-2"] {
        let sink = connect_test_client(&mut h, ui, tau_proto::ClientKind::Ui);
        h.handle_client_event(
            ui,
            TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
                historical_selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
                live_selectors: Vec::new(),
            })),
        )
        .expect("subscribe");
        drive_harness_until_history_complete(&mut h);
        assert!(sink.lock().expect("replay").iter().any(|frame| {
            let HarnessOutputMessage::Deliver(delivery) = &frame.frame else {
                return false;
            };
            delivery.replay
                && matches!(delivery.event.as_ref(),
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == first.agent_prompt_id)
        }));
        assert!(packed(&h));
    }
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next".to_owned()))
        .expect("wake");
    assert!(lifecycle::prompt_context_contains(
        &read_nth_prompt_created(&h, 1),
        &text
    ));
    assert!(!packed(&h));
    h.shutdown().expect("shutdown");
}
