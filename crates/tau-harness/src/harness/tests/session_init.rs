//! Production-wiring tests for bounded session-context provider initialization.

mod binding;

use std::collections::HashSet;
use std::sync::mpsc;

use super::lifecycle::connect_handshaking_tool;
use super::*;
use crate::session_init_deadline::SessionInitDeadline;

/// Queues one extension event through the central production event channel.
fn queue_extension_event(h: &Harness, connection_id: &tau_proto::ConnectionId, event: Event) {
    let message = HarnessInputMessage::emit(event);
    let frame_bytes = tau_proto::ProtocolMessageBytes::new(
        tau_proto::encode_message_to_vec(&message)
            .expect("encode queued session-init event")
            .len() as u64,
    )
    .expect("encoded event frame is nonempty");
    h.runtime_io
        .tx
        .send(HarnessEvent::FromConnection {
            connection_id: connection_id.clone(),
            message: Box::new(message),
            frame_bytes,
            decoded_at: Instant::now(),
        })
        .expect("queue session-init extension event");
}

/// Ensures the production waiter reports absolute expiry with the dedicated
/// session-init error.
#[test]
fn waiter_classifies_absolute_expiry() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    while h.runtime_io.rx.try_recv().is_ok() {}
    h.session_runtime.session_started_delivered = Some(Default::default());
    h.session_runtime.turn_state = TurnState::InitializingSession {
        session_id: h.session_runtime.current_session_id.clone(),
        reason: tau_proto::SessionStartReason::Initial,
        waiting_on: HashSet::from([crate::test_connection_id("missing-provider")]),
    };
    let deadline = SessionInitDeadline::for_test(Instant::now());

    let error = h
        .wait_for_session_init_with_deadline(deadline)
        .expect_err("expired provider wait must fail");
    assert!(matches!(error, HarnessError::SessionInitTimeout));

    h.session_runtime.turn_state = TurnState::Idle;
    h.shutdown().expect("shutdown");
}

/// Ensures unrelated queued traffic cannot make a live provider fail merely
/// because its exact readiness arrives after the removed two-second idle cut.
#[test]
fn waiter_keeps_live_provider_owned_until_readiness_after_old_idle_cut() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let provider = "session-ready-after-contention";
    let _sink = connect_handshaking_tool(&mut h, provider);
    h.handle_extension_message(
        &crate::test_connection_id(provider),
        TestMessage::Ready(tau_proto::Ready { message: None }),
    )
    .expect("ready provider");
    h.handle_extension_event(
        provider,
        TestProtocolItem::Event(Event::ExtensionSessionContextProviderRegister(
            tau_proto::ExtensionSessionContextProviderRegister {},
        )),
    )
    .expect("register provider");
    while h.runtime_io.rx.try_recv().is_ok() {}
    let provider = crate::test_connection_id(provider);
    h.session_runtime.session_started_delivered = Some(Default::default());
    h.session_runtime.turn_state = TurnState::InitializingSession {
        session_id: h.session_runtime.current_session_id.clone(),
        reason: tau_proto::SessionStartReason::Initial,
        waiting_on: HashSet::from([provider.clone()]),
    };
    queue_extension_event(
        &h,
        &provider,
        Event::ExtensionEvent(
            tau_proto::CustomEvent::try_new(
                "test.session_init_contention"
                    .parse()
                    .expect("custom event name"),
                Some(h.session_runtime.current_session_id.clone()),
                CborValue::Null,
            )
            .expect("custom event"),
        ),
    );
    queue_extension_event(
        &h,
        &provider,
        Event::ExtensionSessionContextReady(tau_proto::ExtensionSessionContextReady {
            session_id: h.session_runtime.current_session_id.clone(),
        }),
    );
    let wait_started_before_old_idle_cut = Instant::now() - Duration::from_secs(3);

    h.wait_for_session_init_with_deadline(SessionInitDeadline::new(
        wait_started_before_old_idle_cut,
    ))
    .expect("exact provider readiness must remain authoritative");
    assert!(matches!(h.session_runtime.turn_state, TurnState::Idle));

    h.shutdown().expect("shutdown");
}

/// Ensures queued final readiness wins at the exact deadline and synchronous
/// production finalization cannot retroactively become a provider timeout.
#[test]
fn waiter_prioritizes_final_readiness_and_runs_finalization() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let provider = "session-final-ready";
    let _sink = connect_handshaking_tool(&mut h, provider);
    h.handle_extension_message(
        &crate::test_connection_id(provider),
        TestMessage::Ready(tau_proto::Ready { message: None }),
    )
    .expect("ready provider");
    h.handle_extension_event(
        provider,
        TestProtocolItem::Event(Event::ExtensionSessionContextProviderRegister(
            tau_proto::ExtensionSessionContextProviderRegister {},
        )),
    )
    .expect("register provider");
    while h.runtime_io.rx.try_recv().is_ok() {}
    let provider = crate::test_connection_id(provider);
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .remove(&h.session_runtime.current_session_id);
    h.session_runtime.session_started_delivered = Some(Default::default());
    h.session_runtime.turn_state = TurnState::InitializingSession {
        session_id: h.session_runtime.current_session_id.clone(),
        reason: tau_proto::SessionStartReason::Initial,
        waiting_on: HashSet::from([provider.clone()]),
    };
    queue_extension_event(
        &h,
        &provider,
        Event::ExtensionSessionContextReady(tau_proto::ExtensionSessionContextReady {
            session_id: h.session_runtime.current_session_id.clone(),
        }),
    );
    let deadline = SessionInitDeadline::for_test(Instant::now());

    h.wait_for_session_init_with_deadline(deadline)
        .expect("final readiness and finalization must win");
    assert!(matches!(h.session_runtime.turn_state, TurnState::Idle));
    assert!(
        h.prompt_coordination
            .context_discovery
            .initialized_sessions
            .contains(&h.session_runtime.current_session_id),
        "complete_session_init must record the finalized session"
    );

    h.shutdown().expect("shutdown");
}

/// Park the final readiness acknowledgement with validation set to fail.
fn park_invalid_session(h: &mut Harness, interceptor: tau_proto::ClientKind) {
    connect_ready_configured_extension(h, "source", "source", tau_proto::ClientKind::Tool);
    connect_ready_configured_extension(h, "interceptor", "interceptor", interceptor);
    h.handle_extension_message(
        &crate::test_connection_id("interceptor"),
        HarnessInputMessage::Intercept(tau_proto::Intercept {
            selectors: vec![tau_proto::EventSelector::Exact(
                tau_proto::EventName::EXTENSION_SESSION_CONTEXT_READY,
            )],
            priority: tau_proto::InterceptionPriority::new(0),
        }),
    )
    .expect("intercept readiness");
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("selected role")
        .required_skills = vec!["absent-startup-skill".into()];
    let provider = crate::test_connection_id("source");
    h.handle_extension_message(
        &provider,
        HarnessInputMessage::emit(Event::ExtensionSessionContextProviderRegister(
            tau_proto::ExtensionSessionContextProviderRegister {},
        )),
    )
    .expect("register");
    h.handle_extension_message(
        &provider,
        HarnessInputMessage::Subscribe(tau_proto::Subscribe {
            historical_selectors: vec![],
            live_selectors: vec![tau_proto::EventSelector::Exact(
                tau_proto::EventName::SESSION_STARTED,
            )],
        }),
    )
    .expect("subscribe");
    let session_id = h.session_runtime.current_session_id.clone();
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .remove(&session_id);
    h.start_session_init(session_id.clone(), tau_proto::SessionStartReason::Initial);
    assert!(!h.session_runtime.turn_state.is_idle());
    h.handle_extension_message(
        &provider,
        HarnessInputMessage::emit(Event::ExtensionSessionContextReady(
            tau_proto::ExtensionSessionContextReady { session_id },
        )),
    )
    .expect("park readiness");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
}

/// A disconnect passes the intercepted readiness. Its validation failure
/// must precede both the next event and expiry, unless the disconnect itself
/// fails (a provider transport failure).
#[test]
fn session_init_surfaces_failure_from_disconnected_ready_interceptor() {
    use tau_proto::ClientKind;
    for (kind, remaining) in [
        (ClientKind::Tool, Duration::ZERO),
        (ClientKind::Tool, Duration::from_secs(30)),
        (ClientKind::Provider, Duration::ZERO),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        park_invalid_session(&mut h, kind.clone());
        // Isolate the exact FIFO cut from unrelated persistence wakes.
        let (tx, rx) = mpsc::channel();
        h.runtime_io.rx = rx;
        tx.send(HarnessEvent::Disconnected {
            connection_id: crate::test_connection_id("interceptor"),
        })
        .expect("disconnect");
        tx.send(HarnessEvent::SupervisedWriterCleanupComplete {
            connection_id: crate::test_connection_id("interceptor"),
        })
        .expect("queue cleanup");
        drop(tx);
        let error = h
            .wait_for_session_init_with_deadline(SessionInitDeadline::for_test(
                Instant::now() + remaining,
            ))
            .expect_err("startup must fail");
        if kind == ClientKind::Provider {
            assert!(
                matches!(error, HarnessError::Participant(ref reason) if reason == "provider disconnected"),
                "{error:?}"
            );
            assert!(
                matches!(h.take_pending_publish_error(), Err(HarnessError::Participant(reason)) if reason.contains("absent-startup-skill"))
            );
        } else {
            assert!(
                matches!(error, HarnessError::Participant(ref reason)
                if reason.contains("absent-startup-skill")),
                "{error:?}"
            );
            h.take_pending_publish_error()
                .expect("consumed exactly once");
        }
        assert!(matches!(
            h.runtime_io.rx.try_recv(),
            Ok(HarnessEvent::SupervisedWriterCleanupComplete { .. })
        ));
        h.abort_startup();
    }
}

/// No-provider and already-ready startup still have to report earlier failures.
#[test]
fn startup_fast_paths_surface_pending_failure_once() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    for wait in [
        Harness::wait_for_session_init,
        Harness::wait_for_extensions_ready,
    ] {
        h.runtime_io.publication.pending_error =
            Some(HarnessError::Participant("failed activation".into()));
        assert!(
            matches!(wait(&mut h), Err(HarnessError::Participant(reason)) if reason == "failed activation")
        );
        wait(&mut h).expect("consumed exactly once");
    }
}

/// A fatal publication at the receive boundary is neither timeout nor
/// permission to consume the next FIFO event.
#[test]
fn startup_receives_preserve_publication_failure_over_expiry() {
    use crate::harness::connection_startup::StartupRecvError;
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    for session in [false, true] {
        let (tx, rx) = mpsc::channel();
        h.runtime_io.rx = rx;
        tx.send(HarnessEvent::SupervisedWriterCleanupComplete {
            connection_id: crate::test_connection_id("queued"),
        })
        .expect("queue cleanup");
        h.runtime_io.publication.pending_error =
            Some(HarnessError::Participant("deadline failure".into()));
        let result = if session {
            h.wait_for_session_init_with_deadline(SessionInitDeadline::for_test(Instant::now()))
                .map_err(StartupRecvError::Fatal)
        } else {
            h.recv_event_until(Instant::now()).map(|_| ())
        };
        assert!(
            matches!(result, Err(StartupRecvError::Fatal(HarnessError::Participant(reason))) if reason == "deadline failure")
        );
        h.take_pending_publish_error().expect("consumed once");
        assert!(matches!(
            h.runtime_io.rx.try_recv(),
            Ok(HarnessEvent::SupervisedWriterCleanupComplete { .. })
        ));
    }
}
