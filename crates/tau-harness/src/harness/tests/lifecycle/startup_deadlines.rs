//! Tests for extension and initial UI startup deadlines.

use super::*;
use crate::harness::STARTUP_TIMEOUT;

/// A test sink that releases a waiting Ready sender only after the expired
/// extension's startup notice proves the waiter classified an empty FIFO.
struct StartupTimeoutNoticeSink {
    /// Routed frames retained for the final notice assertion.
    events: Arc<Mutex<Vec<RoutedFrame>>>,
    /// One-shot rendezvous released by the expired extension's notice.
    observed: Option<mpsc::SyncSender<()>>,
    /// Extension name whose timeout notice marks branch completion.
    expired_name: &'static str,
}

impl ConnectionSink for StartupTimeoutNoticeSink {
    fn send(&mut self, event: RoutedFrame) -> Result<(), ConnectionSendError> {
        let observed = matches!(
            peel_inner_event(&event.frame),
            Some(Event::HarnessNotice(notice)) if notice.message.contains(self.expired_name)
        );
        self.events.lock().expect("sink mutex").push(event);
        if observed && let Some(tx) = self.observed.take() {
            tx.send(()).expect("Ready sender awaits timeout notice");
        }
        Ok(())
    }
}

#[test]
fn optional_startup_timeout_is_mandatory_warning_replayed_and_nonfatal() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = quiet_provider_harness(&sp).expect("start");
    let conn_id = "optional-timeout-ext";
    let _extension_sink = connect_handshaking_tool(&mut h, conn_id);
    h.extensions
        .entries
        .get_mut(conn_id)
        .expect("extension entry")
        .require = false;

    h.handle_extensions_startup_timeout()
        .expect("only optional blockers should not fail startup");

    let entry = h.extensions.entries.get(conn_id).expect("extension entry");
    assert_eq!(entry.state, ExtensionState::Disconnected);
    assert!(!entry.respawn_allowed);
    assert!(event_log_contains_source_event(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::HarnessNotice(info)
                if info.level == tau_proto::NoticeLevel::Warning
                    && info.kind == tau_proto::notice_kind::EXTENSION_OPTIONAL_SKIPPED
                    && info.purpose == tau_proto::NoticePurpose::Alert
                    && info.message.contains("optional extension `optional-timeout-ext` was skipped")
                    && info.message.contains("extensions.optional-timeout-ext.startup_timeout_seconds")
                    && info.message.contains("startup logs")
        )
    ));

    let ui_conn: tau_proto::ConnectionId = crate::test_connection_id("late-ui-timeout");
    let ui_sink = connect_test_client(&mut h, ui_conn.as_str(), tau_proto::ClientKind::Ui);
    h.handle_client_event(
        &ui_conn,
        TestProtocolItem::Message(subscribe_history_and_live(vec![EventSelector::Prefix(
            "harness.".to_owned(),
        )])),
    )
    .expect("subscribe");
    let frames = ui_sink.lock().expect("ui sink");
    assert!(frames.iter().any(|routed| matches!(
        peel_inner_event(&routed.frame),
        Some(Event::HarnessNotice(info))
            if info.level == tau_proto::NoticeLevel::Warning
                && info.kind == tau_proto::notice_kind::EXTENSION_OPTIONAL_SKIPPED
                && info.purpose == tau_proto::NoticePurpose::Alert
                && info.message.contains("optional extension `optional-timeout-ext` was skipped")
                && info.message.contains("extensions.optional-timeout-ext.startup_timeout_seconds")
                && info.message.contains("startup logs")
    )));
}

/// A supervised replacement gets its full configured budget even after
/// the general startup window has elapsed while waiting for a slower peer.
#[test]
fn startup_respawn_gets_its_own_deadline() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.extensions.initial_tool_preflight_complete = false;
    let _slow = connect_handshaking_tool(&mut h, "slow-peer");
    let _old = connect_handshaking_tool(&mut h, "retry-tool");
    let config = supervised_test_config("retry-tool", "exec cat >/dev/null");
    let timeout = config.startup_timeout;
    let entry = h.extensions.entries.get_mut("retry-tool").expect("entry");
    entry.state = ExtensionState::Disconnected;
    entry.supervised_config = Some(config);
    let now = Instant::now();
    let wait_deadline = now - Duration::from_secs(3);
    h.extensions.startup_wait_deadline = Some(wait_deadline);
    h.extensions.startup_deadlines.insert(
        crate::test_connection_id("slow-peer"),
        StartupDeadline {
            deadline: now + Duration::from_secs(60),
            name: crate::test_extension_name("slow-peer"),
            require: true,
        },
    );
    h.extensions
        .restart_deadlines
        .insert(crate::test_connection_id("retry-tool"), now);

    let before = Instant::now();
    h.process_runtime_deadlines_at(now);
    let after = Instant::now();
    h.ensure_extension_startup_deadlines(wait_deadline - STARTUP_TIMEOUT);
    assert!(!h.extensions.entries.contains_key("retry-tool"));
    let replacement = h
        .extension_connection_id("retry-tool")
        .expect("replacement");
    let deadline = h.extensions.startup_deadlines[replacement].deadline;
    assert!((before + timeout..=after + timeout).contains(&deadline));
    h.handle_expired_extension_startup_deadlines(now)
        .expect("still starting");
    assert!(matches!(
        h.handle_expired_extension_startup_deadlines(deadline),
        Err(HarnessError::StartupTimeout)
    ));
    assert!(event_log_contains_source_event(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event, Event::HarnessNotice(info) if info.message.contains("startup timed out")
                && info.message.contains("retry-tool") && !info.message.contains("slow-peer")
        )
    ));
    h.shutdown().expect("shutdown");
}

fn replacement_hello() -> HarnessInputMessage {
    HarnessInputMessage::Hello(tau_proto::Hello {
        declaration_inspection: false,
        build_identity: None,
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: crate::test_extension_name("retry-tool"),
        client_kind: tau_proto::ClientKind::Tool,
        expected_session_id: None,
        capabilities: Default::default(),
    })
}

/// Drive writer retirement through its real control event before inspecting
/// the next restart delay or disabled state.
fn finish_cleanup(h: &mut Harness, id: &tau_proto::ConnectionId) {
    while h.extensions.supervised_writers.contains_key(id) {
        let event = h
            .runtime_io
            .rx
            .recv_timeout(Duration::from_secs(10))
            .expect("cleanup event");
        let event = h.expand_component_ingress_wake(event);
        h.handle_runtime_event(event, &mut 0)
            .expect("handle cleanup");
    }
}

#[test]
fn silent_runtime_replacements_release_queued_prompts_and_spend_restart_budget() {
    for operator in [true, false] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let mut config = supervised_test_config("retry-tool", "exec cat >/dev/null");
        config.require = !operator;
        let timeout = config.startup_timeout;
        let (old, _) = connect_supervised_test_process(&mut h, config, tau_proto::ClientKind::Tool);
        h.set_extension_state(&old, ExtensionState::Ready);
        if operator {
            let ui = crate::test_connection_id("operator");
            let _sink = connect_test_client_with_origin(
                &mut h,
                ui.as_str(),
                tau_proto::ClientKind::Ui,
                ConnectionOrigin::Socket,
            );
            h.handle_ui_retry_extension_request(
                &ui,
                tau_proto::UiRetryExtensionRequest {
                    extension_name: Some(crate::test_extension_name("retry-tool")),
                    restart_running: true,
                },
            );
        } else {
            h.extensions
                .entries
                .get_mut(&old)
                .expect("old")
                .restart_attempt = MAX_EXTENSION_RESTART_ATTEMPTS - 1;
            h.handle_runtime_disconnect(old.clone(), &mut 0)
                .expect("EOF");
        }
        finish_cleanup(&mut h, &old);
        let restart = h.extensions.restart_deadlines[&old];
        let before = Instant::now();
        h.process_extension_deadlines_at(restart, restart);
        let after = Instant::now();
        let id = crate::test_connection_id(
            h.extension_connection_id("retry-tool")
                .expect("replacement"),
        );
        assert_ne!(old, id);
        let deadline = h.extensions.replacement_ready_deadlines[&id];
        assert!((before + timeout..=after + timeout).contains(&deadline));
        h.handle_runtime_disconnect(old.clone(), &mut 0)
            .expect("late EOF");
        if !operator {
            h.handle_extension_message(&id, replacement_hello())
                .expect("Hello");
        }
        let agent = ensure_test_user_agent(&mut h);
        h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&agent)
            .expect("agent")
            .dispatch
            .pending_prompts
            .push_back(PendingPrompt::user("run".to_owned()));
        h.try_advance_queue();
        h.process_runtime_deadlines_at(deadline - Duration::from_nanos(1));
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&agent]
                .dispatch
                .pending_prompts
                .len(),
            1
        );
        assert_eq!(h.next_extension_deadline(), Some(deadline));
        h.process_runtime_deadlines_at(deadline);
        assert_eq!(
            h.extensions.entries[&id].state,
            ExtensionState::Disconnected
        );
        assert!(
            h.agent_runtime.agent_registry.agents[&agent]
                .dispatch
                .pending_prompts
                .is_empty()
        );
        assert!(h.extensions.restart_deadlines.is_empty());
        assert!(h.extensions.cleanup_deadlines.contains_key(&id));
        h.handle_runtime_event(
            HarnessEvent::from_connection_observed_at_for_test(
                id.clone(),
                HarnessInputMessage::Ready(Default::default()),
                deadline + Duration::from_nanos(1),
            ),
            &mut 0,
        )
        .expect("ignore Ready after retirement");
        assert_eq!(
            h.extensions.entries[&id].state,
            ExtensionState::Disconnected
        );

        let cleanup = Instant::now();
        let ui = crate::test_connection_id("late-ui");
        let sink = connect_test_client(&mut h, ui.as_str(), tau_proto::ClientKind::Ui);
        h.handle_client_event(
            &ui,
            TestProtocolItem::Message(subscribe_history_and_live(vec![EventSelector::Prefix(
                "harness.".to_owned(),
            )])),
        )
        .expect("late subscription");
        while h.session_runtime.history.has_pending() {
            let event = h
                .runtime_io
                .rx
                .recv_timeout(Duration::from_secs(5))
                .expect("history handoff");
            let event = h.expand_component_ingress_wake(event);
            h.handle_runtime_event(event, &mut 0)
                .expect("complete late subscription");
        }
        assert!(sink.lock().expect("late UI").iter().any(|frame| matches!(
            &frame.frame, HarnessOutputMessage::Deliver(delivery) if delivery.replay &&
                matches!(delivery.event(), Event::HarnessNotice(info)
                    if info.kind == tau_proto::notice_kind::HARNESS_INTERNAL_WARNING
                        && info.level == tau_proto::NoticeLevel::Critical
                        && info.purpose == tau_proto::NoticePurpose::Alert
                        && info.message.contains("extensions.retry-tool.startup_timeout_seconds"))
        )));
        finish_cleanup(&mut h, &id);
        if operator {
            assert!(h.extensions.restart_deadlines[&id] >= cleanup + Duration::from_secs(2));
        } else {
            assert!(h.extensions.restart_budget_disabled.contains(&id));
            assert!(h.extensions.restart_deadlines.is_empty());
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn runtime_replacement_ready_survives_ingress_and_pending_event_at_deadline() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let id = crate::test_connection_id("retry-tool");
    let _sink = connect_handshaking_tool(&mut h, id.as_str());
    h.extensions.entries.get_mut(&id).expect("tool").state = ExtensionState::Spawning;
    let deadline = Instant::now();
    h.extensions
        .replacement_ready_deadlines
        .insert(id.clone(), deadline);
    h.runtime_io
        .component_ingress_tx
        .send_for_test(HarnessEvent::from_connection_observed_at_for_test(
            id.clone(),
            replacement_hello(),
            deadline,
        ))
        .expect("queue Hello");
    let tx = h.runtime_io.component_ingress_tx.clone();
    let ready_id = id.clone();
    let sender = std::thread::spawn(move || {
        tx.send_for_test(HarnessEvent::from_connection_observed_at_for_test(
            ready_id,
            HarnessInputMessage::Ready(Default::default()),
            deadline,
        ))
    });
    h.runtime_io.component_ingress.wait_for_blocked_sender();
    for _ in 0..2 {
        assert_eq!(h.next_extension_deadline(), None);
        let wake = h
            .runtime_io
            .rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wake");
        h.runtime_io.pending_runtime_event = Some(h.expand_component_ingress_wake(wake));
        assert_eq!(h.next_extension_deadline(), None);
        h.process_runtime_deadlines_at(deadline);
        let event = h.runtime_io.pending_runtime_event.take().expect("pending");
        h.handle_runtime_event(event, &mut 0).expect("dispatch");
    }
    sender.join().expect("sender").expect("queued");
    assert_eq!(h.extensions.entries[&id].state, ExtensionState::Ready);
    assert!(!h.extensions.replacement_ready_deadlines.contains_key(&id));
}

#[test]
fn late_runtime_replacement_ready_fails_even_before_timer_pass() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let id = crate::test_connection_id("retry-tool");
    let _sink = connect_handshaking_tool(&mut h, id.as_str());
    let deadline = Instant::now();
    h.extensions
        .replacement_ready_deadlines
        .insert(id.clone(), deadline);
    h.handle_runtime_event(
        HarnessEvent::from_connection_observed_at_for_test(
            id.clone(),
            HarnessInputMessage::Ready(Default::default()),
            deadline + Duration::from_nanos(1),
        ),
        &mut 0,
    )
    .expect("isolate late replacement");
    assert_eq!(
        h.extensions.entries[&id].state,
        ExtensionState::Disconnected
    );
}

/// A silent peer's earlier deadline must wake a receive already targeting
/// the original, longer startup window.
#[test]
fn startup_receive_honors_earlier_extension_deadline() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let now = Instant::now();
    let caller = now + Duration::from_secs(10);
    h.extensions.startup_wait_deadline = Some(caller);
    h.extensions.startup_deadlines.insert(
        crate::test_connection_id("silent"),
        StartupDeadline {
            deadline: now,
            name: crate::test_extension_name("silent"),
            require: true,
        },
    );
    assert!(matches!(
        h.recv_event_until(caller),
        Err(crate::harness::connection_startup::StartupRecvError::Timeout)
    ));
    assert!(Instant::now() < caller);
    h.shutdown().expect("shutdown");
}

/// Ensures a required extension's configured deadline fails only that expired
/// peer, leaving a concurrently initializing peer with a later deadline out of
/// the startup diagnostic.
#[test]
fn required_extension_startup_deadlines_are_independent() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = quiet_provider_harness(&sp).expect("start");
    let expired = crate::test_connection_id("expired-required");
    let later = crate::test_connection_id("later-required");
    let _expired_sink = connect_handshaking_tool(&mut h, expired.as_str());
    let _later_sink = connect_handshaking_tool(&mut h, later.as_str());
    let now = Instant::now();
    h.extensions.startup_deadlines.insert(
        expired.clone(),
        StartupDeadline {
            deadline: now,
            name: crate::test_extension_name("expired-required"),
            require: true,
        },
    );
    h.extensions.startup_deadlines.insert(
        later.clone(),
        StartupDeadline {
            deadline: now + Duration::from_secs(10),
            name: crate::test_extension_name("later-required"),
            require: true,
        },
    );

    let error = h
        .handle_expired_extension_startup_deadlines(now)
        .expect_err("expired required extension fails startup");

    assert!(matches!(error, HarnessError::StartupTimeout));
    assert!(event_log_contains_source_event(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::HarnessNotice(info)
                if info.message.contains("expired-required")
                    && !info.message.contains("later-required")
        )
    ));
    assert_eq!(
        h.extensions.startup_deadlines.get(&later),
        Some(&StartupDeadline {
            deadline: now + Duration::from_secs(10),
            name: crate::test_extension_name("later-required"),
            require: true,
        })
    );
}

/// Ensures the already-due empty-FIFO waiter expires only the elapsed optional
/// peer, then accepts a required peer's Ready at its unchanged later deadline.
#[test]
fn empty_startup_fifo_preserves_later_required_extension_deadline() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.extensions.initial_tool_preflight_complete = false;
    let expired = crate::test_connection_id("expired-optional-empty-fifo");
    let later = crate::test_connection_id("later-required-empty-fifo");
    let _expired_sink = connect_handshaking_tool(&mut h, expired.as_str());
    let _later_sink = connect_handshaking_tool(&mut h, later.as_str());
    h.extensions
        .entries
        .get_mut(&expired)
        .expect("expired extension")
        .require = false;
    let now = Instant::now();
    let expired_deadline = now - Duration::from_secs(1);
    let later_deadline = now + Duration::from_secs(10);
    h.extensions.startup_deadlines.insert(
        expired.clone(),
        StartupDeadline {
            deadline: expired_deadline,
            name: crate::test_extension_name("expired-optional-empty-fifo"),
            require: false,
        },
    );
    h.extensions.startup_deadlines.insert(
        later.clone(),
        StartupDeadline {
            deadline: later_deadline,
            name: crate::test_extension_name("later-required-empty-fifo"),
            require: true,
        },
    );
    assert_eq!(h.extensions.pending_connects, 0);
    assert!(!h.extensions_all_ready());
    assert!(!h.extensions.initial_tool_preflight_complete);
    assert!(
        h.runtime_io
            .component_ingress
            .startup_frame_observations()
            .is_empty()
    );
    assert!(matches!(
        h.runtime_io.rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));

    let notice_events = Arc::new(Mutex::new(Vec::new()));
    let (observed_tx, observed_rx) = mpsc::sync_channel(0);
    let ui_connection = crate::test_connection_id("startup-timeout-observer");
    h.runtime_io.bus.connect(Connection::new(
        PendingConnectionMetadata {
            id: Some(ui_connection.clone()),
            name: crate::test_extension_name("startup-timeout-observer"),
            kind: tau_proto::ClientKind::Ui,
            origin: ConnectionOrigin::InMemory,
        },
        Box::new(StartupTimeoutNoticeSink {
            events: Arc::clone(&notice_events),
            observed: Some(observed_tx),
            expired_name: "expired-optional-empty-fifo",
        }),
    ));
    h.handle_client_event(
        &ui_connection,
        TestProtocolItem::Message(subscribe_history_and_live(vec![EventSelector::Prefix(
            "harness.".to_owned(),
        )])),
    )
    .expect("subscribe timeout observer");

    let ready_tx = h.runtime_io.tx.clone();
    let ready_connection = later.clone();
    let ready = thread::spawn(move || {
        observed_rx
            .recv()
            .expect("waiter emits expired extension notice");
        ready_tx
            .send(HarnessEvent::from_connection_observed_at_for_test(
                ready_connection,
                HarnessInputMessage::Ready(Default::default()),
                later_deadline,
            ))
            .expect("deliver later Ready after empty-FIFO classification");
    });

    h.wait_for_extensions_ready_at(now - STARTUP_TIMEOUT)
        .expect("later required extension retains its independent deadline");
    ready.join().expect("Ready sender joins");

    assert_eq!(
        h.extensions.entries[&expired].state,
        ExtensionState::Disconnected
    );
    assert_eq!(h.extensions.entries[&later].state, ExtensionState::Ready);
    assert!(!h.extensions.startup_deadlines.contains_key(&expired));
    assert!(!h.extensions.startup_deadlines.contains_key(&later));
    assert!(h.extensions.initial_tool_preflight_complete);
    let notices = notice_events.lock().expect("notice sink");
    assert!(notices.iter().any(|frame| matches!(
        peel_inner_event(&frame.frame),
        Some(Event::HarnessNotice(notice))
            if notice.message.contains("expired-optional-empty-fifo")
                && !notice.message.contains("later-required-empty-fifo")
    )));
}

/// Ensures an already-due general deadline with only pending connects retains
/// the terminal fallback instead of repeatedly continuing an empty FIFO.
#[test]
fn empty_startup_fifo_with_pending_connect_uses_terminal_fallback() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.extensions.pending_connects = 1;

    let error = h
        .wait_for_extensions_ready_at(Instant::now() - STARTUP_TIMEOUT)
        .expect_err("pending-only startup cannot make progress from an empty FIFO");

    assert!(matches!(error, HarnessError::StartupTimeout));
    assert_eq!(h.extensions.pending_connects, 1);
}

/// Ensures an externally managed queued peer retains its one startup-wait
/// deadline through unrelated events rather than receiving a fresh deadline for
/// every event the harness processes.
#[test]
fn required_pending_external_extension_deadline_survives_event_churn() {
    fn dormant_extension(mut reader: UnixStream, _writer: UnixStream) -> Result<(), String> {
        let mut byte = [0_u8; 1];
        let _ = reader.read(&mut byte).map_err(|error| error.to_string())?;
        Ok(())
    }

    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = quiet_provider_harness(&sp).expect("start");
    let spawned = spawn_in_process(
        "queued-required",
        tau_proto::ClientKind::Tool,
        dormant_extension,
        &h.runtime_io.tx,
        &h.runtime_io.component_ingress_tx,
    )
    .expect("spawn queued extension");
    let connection_id = spawned.connection_id.clone();
    let (unrelated_client, _unrelated_peer) = UnixStream::pair().expect("unrelated client");
    h.runtime_io
        .tx
        .send(HarnessEvent::NewClient(unrelated_client))
        .expect("queue unrelated event");
    h.queue_extension_connect(ExtensionConnectCommand {
        entry: ExtensionEntry {
            tool_prefix: None,
            name: crate::test_extension_name("queued-required"),
            instance_id: 701.into(),
            connection_id: connection_id.clone(),
            kind: tau_proto::ClientKind::Tool,
            peer_capabilities: Default::default(),
            build_identity: None,
            require: true,
            respawn_allowed: false,
            pid: Some(std::process::id()),
            in_process_thread: Some(spawned.thread),
            supervised_config: None,
            secrets: BTreeMap::new(),
            absent_optional_secrets: Default::default(),
            restart_attempt: 0,
            state: ExtensionState::Spawning,
            protocol_io: spawned.protocol_io,
        },
        origin: ConnectionOrigin::InMemory,
        writer_tx: spawned.writer_tx,
        initialized_ack: spawned.initialized_ack,
        supervised_writer: None,
        replaces: None,
    })
    .expect("queue extension");

    let error = h
        .wait_for_extensions_ready_at(Instant::now() - Duration::from_secs(3))
        .expect_err("expired pending required extension fails startup");

    assert!(matches!(error, HarnessError::StartupTimeout));
    assert!(h.extensions.entries.contains_key(&connection_id));
    assert!(event_log_contains_source_event(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::HarnessNotice(info) if info.message.contains("queued-required")
        )
    ));
}

/// Ensures authenticated Ready classification uses its decode observation:
/// D-minus-epsilon and D are accepted after queued handling, while
/// D-plus-epsilon remains fail-closed.
#[test]
fn ready_decode_observation_owns_extension_startup_deadline_boundary() {
    let epsilon = Duration::from_nanos(1);
    for (name, offset, accepted) in [
        ("before", Some(epsilon), true),
        ("at", None, true),
        ("after", Some(epsilon), false),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let connection_id = crate::test_connection_id(format!("deadline-ready-{name}"));
        let _sink = connect_handshaking_tool(&mut h, connection_id.as_str());
        let deadline = Instant::now() - Duration::from_secs(1);
        h.extensions.startup_deadlines.insert(
            connection_id.clone(),
            StartupDeadline {
                deadline,
                name: crate::test_extension_name(format!("deadline-ready-{name}")),
                require: true,
            },
        );
        let decoded_at = match (accepted, offset) {
            (true, Some(offset)) => deadline - offset,
            (true, None) => deadline,
            (false, Some(offset)) => deadline + offset,
            (false, None) => unreachable!("late case has an offset"),
        };
        h.runtime_io
            .tx
            .send(HarnessEvent::from_connection_observed_at_for_test(
                connection_id.clone(),
                HarnessInputMessage::Ready(Default::default()),
                decoded_at,
            ))
            .expect("queue ready");

        let result = h.wait_for_extensions_ready_at(deadline - STARTUP_TIMEOUT);
        if accepted {
            result.expect("on-time decoded Ready activates after queued handling");
            assert_eq!(
                h.extensions.entries[&connection_id].state,
                ExtensionState::Ready
            );
            assert!(!h.extensions.startup_deadlines.contains_key(&connection_id));
        } else {
            assert!(matches!(result, Err(HarnessError::StartupTimeout)));
            assert_eq!(
                h.extensions.entries[&connection_id].state,
                ExtensionState::Handshaking
            );
            assert!(!h.extensions.ready_received.contains(&connection_id));
        }
    }
}

/// Ensures an on-time Ready blocked behind its own decoded Hello authenticates
/// before expiry and then activates through the real bounded ingress lane.
#[test]
fn ready_blocked_behind_hello_retains_decode_deadline_authority() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let connection_id = crate::test_connection_id("queued-hello-ready");
    let _sink = connect_handshaking_tool(&mut h, connection_id.as_str());
    h.extensions
        .entries
        .get_mut(&connection_id)
        .expect("extension entry")
        .state = ExtensionState::Spawning;
    let deadline = Instant::now() - Duration::from_secs(1);
    h.extensions.startup_deadlines.insert(
        connection_id.clone(),
        StartupDeadline {
            deadline,
            name: crate::test_extension_name("queued-hello-ready"),
            require: true,
        },
    );
    let (unrelated_server, _unrelated_peer) = UnixStream::pair().expect("unrelated pair");
    h.runtime_io
        .tx
        .send(HarnessEvent::NewClient(unrelated_server))
        .expect("queue unrelated event ahead of Hello");
    h.runtime_io
        .component_ingress_tx
        .send_for_test(HarnessEvent::from_connection_observed_at_for_test(
            connection_id.clone(),
            HarnessInputMessage::Hello(tau_proto::Hello {
                declaration_inspection: false,
                build_identity: None,
                protocol_version: tau_proto::PROTOCOL_VERSION,
                client_name: crate::test_extension_name("queued-hello-ready"),
                client_kind: tau_proto::ClientKind::Tool,
                expected_session_id: None,
                capabilities: Default::default(),
            }),
            deadline - Duration::from_nanos(2),
        ))
        .expect("occupy ingress with Hello");
    let ready_sender = h.runtime_io.component_ingress_tx.clone();
    let ready_connection = connection_id.clone();
    let ready = std::thread::spawn(move || {
        ready_sender.send_for_test(HarnessEvent::from_connection_observed_at_for_test(
            ready_connection,
            HarnessInputMessage::Ready(Default::default()),
            deadline - Duration::from_nanos(1),
        ))
    });
    h.runtime_io.component_ingress.wait_for_blocked_sender();

    h.wait_for_extensions_ready_at(deadline - STARTUP_TIMEOUT)
        .expect("decoded Hello and Ready retain deadline authority");

    assert_eq!(
        h.extensions.entries[&connection_id].state,
        ExtensionState::Ready
    );
    assert!(!h.extensions.startup_deadlines.contains_key(&connection_id));
    assert_eq!(ready.join().expect("Ready sender joins"), Ok(()));
}

/// Ensures handling one on-time Ready does not expire another on-time Ready
/// that is queued behind it in the real one-slot component ingress.
#[test]
fn ready_blocked_behind_ready_retains_decode_deadline_authority() {
    for (case, blocked_is_required) in [("required", true), ("optional", false)] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let first = crate::test_connection_id(format!("queued-ready-first-{case}"));
        let blocked = crate::test_connection_id(format!("queued-ready-blocked-{case}"));
        let _first_sink = connect_handshaking_tool(&mut h, first.as_str());
        let _blocked_sink = connect_handshaking_tool(&mut h, blocked.as_str());
        h.extensions
            .entries
            .get_mut(&blocked)
            .expect("blocked extension entry")
            .require = blocked_is_required;
        let deadline = Instant::now() - Duration::from_secs(1);
        h.extensions.startup_deadlines.insert(
            first.clone(),
            StartupDeadline {
                deadline,
                name: crate::test_extension_name(format!("queued-ready-first-{case}")),
                require: true,
            },
        );
        h.extensions.startup_deadlines.insert(
            blocked.clone(),
            StartupDeadline {
                deadline,
                name: crate::test_extension_name(format!("queued-ready-blocked-{case}")),
                require: blocked_is_required,
            },
        );
        h.runtime_io
            .component_ingress_tx
            .send_for_test(HarnessEvent::from_connection_observed_at_for_test(
                first.clone(),
                HarnessInputMessage::Ready(Default::default()),
                deadline,
            ))
            .expect("occupy ingress with first Ready");
        let blocked_sender = h.runtime_io.component_ingress_tx.clone();
        let blocked_connection = blocked.clone();
        let ready = std::thread::spawn(move || {
            blocked_sender.send_for_test(HarnessEvent::from_connection_observed_at_for_test(
                blocked_connection,
                HarnessInputMessage::Ready(Default::default()),
                deadline,
            ))
        });
        h.runtime_io.component_ingress.wait_for_blocked_sender();

        let result = h.wait_for_extensions_ready_at(deadline - STARTUP_TIMEOUT);
        let sender_result = ready.join().expect("blocked Ready sender joins");

        assert_eq!(sender_result, Ok(()));
        result.expect("both decoded Ready frames retain deadline authority");
        assert_eq!(h.extensions.entries[&first].state, ExtensionState::Ready);
        assert_eq!(h.extensions.entries[&blocked].state, ExtensionState::Ready);
        assert!(!h.extensions.startup_deadlines.contains_key(&first));
        assert!(!h.extensions.startup_deadlines.contains_key(&blocked));
        assert!(!event_log_events(&h).iter().any(|event| matches!(
            event,
            Event::HarnessNotice(notice)
                if notice.message.contains(blocked.as_str())
                    && notice.message.contains("startup_timeout_seconds")
        )));
    }
}

/// Ensures one pending on-time Ready protects only its exact connection and
/// cannot defer a silent required peer's earlier independent deadline.
#[test]
fn pending_ready_does_not_extend_silent_peer_startup_deadline() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let silent = crate::test_connection_id("silent-required");
    let pending = crate::test_connection_id("pending-ready");
    let _silent_sink = connect_handshaking_tool(&mut h, silent.as_str());
    let _pending_sink = connect_handshaking_tool(&mut h, pending.as_str());
    let now = Instant::now();
    h.extensions.startup_deadlines.insert(
        silent.clone(),
        StartupDeadline {
            deadline: now - Duration::from_secs(1),
            name: crate::test_extension_name("silent-required"),
            require: true,
        },
    );
    h.extensions.startup_deadlines.insert(
        pending.clone(),
        StartupDeadline {
            deadline: now + Duration::from_secs(10),
            name: crate::test_extension_name("pending-ready"),
            require: true,
        },
    );
    let (admitted_rx, wake_release) = h.runtime_io.component_ingress.pause_next_wake_for_test();
    let pending_sender = h.runtime_io.component_ingress_tx.clone();
    let pending_connection = pending.clone();
    let ready = std::thread::spawn(move || {
        pending_sender.send_for_test(HarnessEvent::from_connection_observed_at_for_test(
            pending_connection,
            HarnessInputMessage::Ready(Default::default()),
            now,
        ))
    });
    admitted_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("pending Ready admitted before wake");
    let (classified_tx, classified_rx) = mpsc::channel();
    let release = std::thread::spawn(move || {
        let classified = classified_rx.recv_timeout(Duration::from_secs(1));
        wake_release.send(()).expect("release pending Ready wake");
        classified
    });

    let result = h.wait_for_extensions_ready_at(now - STARTUP_TIMEOUT);
    let _ = classified_tx.send(());

    assert!(matches!(result, Err(HarnessError::StartupTimeout)));
    release
        .join()
        .expect("release helper joins")
        .expect("silent peer classifies before pending Ready wake");
    assert_eq!(ready.join().expect("Ready sender joins"), Ok(()));
    assert_eq!(
        h.extensions.entries[&silent].state,
        ExtensionState::Handshaking
    );
    assert_eq!(
        h.extensions.entries[&pending].state,
        ExtensionState::Handshaking
    );
    assert!(h.extensions.startup_deadlines.contains_key(&pending));
}

/// Ensures an on-time Ready admitted before its ingress wake still wins when
/// the startup receive deadline expires while the producer is descheduled.
#[test]
fn ready_admitted_before_delayed_wake_retains_decode_deadline_authority() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let connection_id = crate::test_connection_id("ready-before-wake");
    let _sink = connect_handshaking_tool(&mut h, connection_id.as_str());
    let deadline = Instant::now() + Duration::from_millis(20);
    h.extensions.startup_deadlines.insert(
        connection_id.clone(),
        StartupDeadline {
            deadline,
            name: crate::test_extension_name("ready-before-wake"),
            require: true,
        },
    );
    let (admitted_rx, wake_release) = h.runtime_io.component_ingress.pause_next_wake_for_test();
    let (observed_rx, observation_release) = h
        .runtime_io
        .component_ingress
        .pause_next_observation_for_test();
    let sender = h.runtime_io.component_ingress_tx.clone();
    let ready = std::thread::spawn(move || {
        sender.send_for_test(HarnessEvent::from_connection_observed_at_for_test(
            connection_id,
            HarnessInputMessage::Ready(Default::default()),
            deadline - Duration::from_nanos(1),
        ))
    });
    admitted_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("Ready admitted before wake");
    // A fatal publication takes precedence even over an observed on-time
    // frame. Leave the observation intact for the ordinary wait below.
    h.runtime_io.publication.pending_error =
        Some(HarnessError::Participant("fatal startup".into()));
    assert!(
        matches!(h.wait_for_extensions_ready_at(deadline - STARTUP_TIMEOUT),
        Err(HarnessError::Participant(reason)) if reason == "fatal startup")
    );

    let release = std::thread::spawn(move || {
        let observed = observed_rx.recv_timeout(Duration::from_secs(1));
        observation_release
            .send(())
            .expect("release startup observation");
        wake_release.send(()).expect("release ingress wake");
        observed
    });
    let result = h.wait_for_extensions_ready_at(deadline - STARTUP_TIMEOUT);

    release
        .join()
        .expect("release helper joins")
        .expect("waiter rechecks admitted Ready after receive timeout");
    result.expect("admitted on-time Ready survives delayed wake");
    assert_eq!(ready.join().expect("Ready sender joins"), Ok(()));
}

/// Ensures the initial authenticated UI Subscribe uses the same exact decode
/// boundary without allowing a late Subscribe to revive startup.
#[test]
fn initial_ui_subscribe_decode_observation_owns_startup_deadline_boundary() {
    let epsilon = Duration::from_nanos(1);
    for (offset, accepted) in [(Some(epsilon), true), (None, true), (Some(epsilon), false)] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let (server, _client) = UnixStream::pair().expect("initial UI pair");
        let connection_id = h.accept_client(server).expect("accept initial UI");
        let started_at = Instant::now() - Duration::from_secs(3);
        let deadline = started_at + STARTUP_TIMEOUT;
        h.runtime_io
            .tx
            .send(HarnessEvent::from_connection_observed_at_for_test(
                connection_id.clone(),
                HarnessInputMessage::Hello(tau_proto::Hello {
                    declaration_inspection: false,
                    build_identity: None,
                    protocol_version: tau_proto::PROTOCOL_VERSION,
                    client_name: crate::test_extension_name("deadline-ui"),
                    client_kind: tau_proto::ClientKind::Ui,
                    expected_session_id: None,
                    capabilities: Default::default(),
                }),
                started_at,
            ))
            .expect("queue initial UI Hello");
        let decoded_at = match (accepted, offset) {
            (true, Some(offset)) => deadline - offset,
            (true, None) => deadline,
            (false, Some(offset)) => deadline + offset,
            (false, None) => unreachable!("late case has an offset"),
        };
        h.runtime_io
            .tx
            .send(HarnessEvent::from_connection_observed_at_for_test(
                connection_id,
                HarnessInputMessage::Subscribe(tau_proto::Subscribe {
                    historical_selectors: Vec::new(),
                    live_selectors: Vec::new(),
                }),
                decoded_at,
            ))
            .expect("queue initial UI Subscribe");

        let result = h.wait_for_initial_ui_subscribe_at(started_at);
        if accepted {
            result.expect("on-time decoded Subscribe survives queued handling");
        } else {
            assert!(matches!(result, Err(HarnessError::StartupTimeout)));
        }
    }
}

/// Ensures an on-time authenticated initial Subscribe admitted before its
/// ingress wake still wins when the receive deadline expires first.
#[test]
fn initial_subscribe_admitted_before_delayed_wake_retains_decode_authority() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let (server, _client) = UnixStream::pair().expect("initial UI pair");
    let connection_id = h.accept_client(server).expect("accept initial UI");
    assert!(
        !h.handle_startup_from_connection(
            &connection_id,
            HarnessInputMessage::Hello(tau_proto::Hello {
                declaration_inspection: false,
                build_identity: None,
                protocol_version: tau_proto::PROTOCOL_VERSION,
                client_name: crate::test_extension_name("subscribe-before-wake"),
                client_kind: tau_proto::ClientKind::Ui,
                expected_session_id: None,
                capabilities: Default::default(),
            }),
        )
        .expect("authenticate initial UI")
    );
    let deadline = Instant::now() + Duration::from_millis(20);
    let (admitted_rx, wake_release) = h.runtime_io.component_ingress.pause_next_wake_for_test();
    let (observed_rx, observation_release) = h
        .runtime_io
        .component_ingress
        .pause_next_observation_for_test();
    let sender = h.runtime_io.component_ingress_tx.clone();
    let subscribe = std::thread::spawn(move || {
        sender.send_for_test(HarnessEvent::from_connection_observed_at_for_test(
            connection_id,
            HarnessInputMessage::Subscribe(tau_proto::Subscribe {
                historical_selectors: Vec::new(),
                live_selectors: Vec::new(),
            }),
            deadline - Duration::from_nanos(1),
        ))
    });
    admitted_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("Subscribe admitted before wake");
    // A fatal publication takes precedence even over an observed on-time
    // frame. Leave the observation intact for the ordinary wait below.
    h.runtime_io.publication.pending_error =
        Some(HarnessError::Participant("fatal startup".into()));
    assert!(
        matches!(h.wait_for_initial_ui_subscribe_at(deadline - STARTUP_TIMEOUT),
        Err(HarnessError::Participant(reason)) if reason == "fatal startup")
    );

    let release = std::thread::spawn(move || {
        let observed = observed_rx.recv_timeout(Duration::from_secs(1));
        observation_release
            .send(())
            .expect("release startup observation");
        wake_release.send(()).expect("release ingress wake");
        observed
    });
    let result = h.wait_for_initial_ui_subscribe_at(deadline - STARTUP_TIMEOUT);

    release
        .join()
        .expect("release helper joins")
        .expect("waiter rechecks admitted Subscribe after receive timeout");
    result.expect("admitted on-time Subscribe survives delayed wake");
    assert_eq!(subscribe.join().expect("Subscribe sender joins"), Ok(()));
}

/// Ensures an optional peer that expires before its queued connect installs is
/// disconnected on install, while a later peer reaches Ready and closes the
/// initial activation barrier.
#[test]
fn expired_optional_pending_extension_is_disabled_without_blocking_later_ready() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = quiet_provider_harness(&sp).expect("start");
    let later = crate::test_connection_id("later-ready");
    let _later_sink = connect_handshaking_tool(&mut h, later.as_str());
    let mut config = supervised_test_config("queued-optional", "exec sleep 60");
    config.require = false;
    let spawned = spawn_supervised(
        &config,
        tau_proto::ClientKind::Tool,
        &h.session_runtime.current_session_id,
        None,
        &h.runtime_io.tx,
        &h.runtime_io.component_ingress_tx,
        &h.session_runtime.state_dir,
        h.session_runtime.storage_mode.is_memory_only(),
        &Default::default(),
        None,
        0,
    )
    .expect("spawn optional extension");
    let optional = spawned.connection_id.clone();
    h.queue_extension_connect(ExtensionConnectCommand {
        entry: ExtensionEntry {
            tool_prefix: None,
            name: crate::test_extension_name("queued-optional"),
            instance_id: 702.into(),
            connection_id: optional.clone(),
            kind: tau_proto::ClientKind::Tool,
            peer_capabilities: Default::default(),
            build_identity: None,
            require: false,
            respawn_allowed: false,
            pid: Some(spawned.child_pid),
            in_process_thread: None,
            supervised_config: Some(config),
            secrets: BTreeMap::new(),
            absent_optional_secrets: Default::default(),
            restart_attempt: 0,
            state: ExtensionState::Spawning,
            protocol_io: spawned.protocol_io,
        },
        origin: ConnectionOrigin::Supervised,
        writer_tx: spawned.writer_tx,
        initialized_ack: spawned.initialized_ack,
        supervised_writer: Some(spawned.writer),
        replaces: None,
    })
    .expect("queue optional extension");
    let now = Instant::now();
    h.extensions.startup_deadlines.insert(
        optional.clone(),
        StartupDeadline {
            deadline: now,
            name: crate::test_extension_name("queued-optional"),
            require: false,
        },
    );
    h.extensions.startup_deadlines.insert(
        later.clone(),
        StartupDeadline {
            deadline: now + Duration::from_secs(10),
            name: crate::test_extension_name("later-ready"),
            require: true,
        },
    );
    h.runtime_io
        .tx
        .send(HarnessEvent::from_connection_for_test(
            later.clone(),
            HarnessInputMessage::Ready(Default::default()),
        ))
        .expect("queue later Ready");

    h.wait_for_extensions_ready_at(now)
        .expect("optional expiry is nonfatal");

    assert_eq!(
        h.extensions.entries[&optional].state,
        ExtensionState::Disconnected
    );
    assert_eq!(h.extensions.entries[&later].state, ExtensionState::Ready);
    assert!(!h.extensions.startup_deadlines.contains_key(&optional));
    assert!(!h.extensions.startup_deadlines.contains_key(&later));
    assert!(h.extensions.initial_tool_preflight_complete);
    assert!(h.extensions.supervised_writers.contains_key(&optional));
    assert!(h.extensions.cleanup_deadlines.contains_key(&optional));
    h.shutdown()
        .expect("supervised optional child is reaped during bounded shutdown");
}

#[test]
fn required_startup_timeout_remains_startup_timeout() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = quiet_provider_harness(&sp).expect("start");
    let conn_id = "required-timeout-ext";
    let _extension_sink = connect_handshaking_tool(&mut h, conn_id);

    let error = h
        .handle_extensions_startup_timeout()
        .expect_err("required blocker should keep startup timeout behavior");

    assert!(matches!(error, HarnessError::StartupTimeout));
    assert!(event_log_contains_source_event(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::HarnessNotice(info)
                if info.level == tau_proto::NoticeLevel::Warning
                    && info.message.contains("startup timed out waiting for required extension")
                    && info.message.contains("required-timeout-ext")
        )
    ));
}
