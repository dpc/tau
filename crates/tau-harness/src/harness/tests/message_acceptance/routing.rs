//! Real Emit, worker, and interception cuts for journal selection.

use std::sync::mpsc;

use super::super::replay::append_agent_creation;
use super::*;
use crate::event::HarnessCommand;

const WAIT: Duration = Duration::from_secs(5);

fn emit(h: &mut Harness, id: &AgentId, key: &str, received: Instant) {
    let mut report = request(h, id, key).report;
    report.message_id = tau_proto::MessageFactId::new(key);
    report.publisher_extension_id = tau_proto::RawMessagePublisherId::new("gccp");
    report.delivery_delay = Some(Duration::from_secs(120));
    submit_at(
        h,
        HarnessInputMessage::emit(Event::MessageDeliveredReported(report)),
        received,
    );
}

fn facts(h: &Harness) -> Vec<String> {
    event_log_events(h)
        .iter()
        .filter_map(|event| {
            let Event::MessageDelivered(fact) = event else {
                return None;
            };
            assert_eq!(fact.publisher_extension_id.as_str(), "gccp");
            Some(fact.message_id.as_str().to_owned())
        })
        .collect()
}

/// Hide a prepared target behind an independent read-only view of the same
/// durable prefix, as seen before a successful local load.
fn cold_view(
    h: &mut Harness,
    id: &AgentId,
    owner: Arc<tau_core::SemanticPersistenceOwner>,
) -> AgentStore {
    assert_eq!(
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("owner")
            .wait_for_latest_durability_for_test(WAIT),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    let store = &mut h.session_runtime.agent_store;
    let cold = AgentStore::open_managed(store.agents_dir(), owner).expect("cold store");
    let registry = &mut h.agent_runtime.agent_registry;
    registry.roster_loaded.remove(id);
    registry.agent_routes.remove(id);
    std::mem::replace(store, cold)
}

fn consume_wake(h: &mut Harness) {
    let deadline = Instant::now() + WAIT;
    loop {
        let event = h
            .runtime_io
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("worker wake");
        if matches!(
            event,
            HarnessEvent::Command(HarnessCommand::MessageProbeProgress)
        ) {
            h.handle_runtime_event(event, &mut 0).expect("completion");
            return;
        }
    }
}

/// Block authorization inside strict replay. The raw report is visible before
/// completion, an unrelated warm target progresses, and a now-warm successor
/// cannot overtake its predecessor or reset the original delivery deadline.
#[test]
fn message_probe_preserves_receipt_and_fifo_across_load_and_disconnect() {
    let td = TempDir::new().expect("root");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let other = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let other = durable_agent_id_for_conversation(&h, &other);
    bridge(&mut h);
    let owner =
        Arc::new(tau_core::SemanticPersistenceOwner::new(Default::default()).expect("reader"));
    let (entered, started) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let gate = Mutex::new(Some(wait));
    owner.bind_agent_load_policy(move |_| {
        if let Some(wait) = gate.lock().expect("gate").take() {
            entered.send(()).expect("test");
            wait.recv_timeout(WAIT).expect("release reader");
        }
        true
    });
    let warm = cold_view(&mut h, &id, owner);
    let received = Instant::now() - Duration::from_secs(45);
    emit(&mut h, &id, "first", received);
    started.recv_timeout(WAIT).expect("strict probe began");
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::MessageDeliveredReported(_)
        )),
        1
    );
    assert!(facts(&h).is_empty());
    h.session_runtime.agent_store = warm;
    h.agent_runtime
        .agent_registry
        .roster_loaded
        .insert(id.clone());
    h.agent_runtime
        .agent_registry
        .agent_routes
        .insert(id.clone(), cid.clone());
    emit(&mut h, &id, "second", Instant::now());
    emit(&mut h, &other, "unrelated", Instant::now());
    assert_eq!(facts(&h), ["unrelated"]);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .is_empty()
    );
    h.handle_disconnect(&crate::test_connection_id("accept-bridge"));
    connect_ready_message_publisher(&mut h, "accept-bridge", "replacement");
    release.send(()).expect("release");
    consume_wake(&mut h);
    assert_eq!(facts(&h), ["unrelated", "first", "second"]);
    let wake = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_message_wakes
        .front()
        .expect("first wake");
    assert_eq!(
        wake.delivery_schedule
            .as_ref()
            .expect("schedule")
            .deadline(DeliveryDeadlineKind::Idle),
        Some(received + Duration::from_secs(120))
    );
}

/// Strict positive with no lease cannot silently become a fallback. Nor can a
/// successful lookup authorize a different creation at the same parsed ID.
#[test]
fn message_probe_does_not_acquire_or_retarget_a_writer() {
    let td = TempDir::new().expect("root");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    bridge(&mut h);
    let owner =
        Arc::new(tau_core::SemanticPersistenceOwner::new(Default::default()).expect("reader"));
    let _original = cold_view(&mut h, &id, owner);
    assert!(
        h.session_runtime
            .agent_store
            .agent_has_committed_identity(&id)
    );
    emit(&mut h, &id, "unprepared", Instant::now());
    consume_wake(&mut h);
    assert!(facts(&h).is_empty());
    emit(&mut h, &id, "replacement", Instant::now());
    let mut replacement = AgentStore::open_fixture(td.path().join("other")).expect("replacement");
    append_agent_creation(&mut replacement, id.as_str());
    h.session_runtime.agent_store = replacement;
    consume_wake(&mut h);
    assert!(facts(&h).is_empty());
    assert!(event_log_events(&h).iter().any(
        |event| matches!(event,Event::HarnessNotice(n) if n.message.contains("creation changed"))
    ));
    assert_eq!(
        h.session_runtime
            .agent_store
            .agent_events(id.as_str())
            .expect("replacement records")
            .len(),
        1
    );
}

/// Even a ready but unconsumed result retains the permit. A generation
/// transition discards the old queue, and a fresh report gets a fresh probe.
#[test]
fn message_probe_pressure_and_generation_fence() {
    let td = TempDir::new().expect("root");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    bridge(&mut h);
    let id = crate::parse_agent_id("unknown");
    for _ in 0..65 {
        emit(&mut h, &id, "old", Instant::now());
    }
    assert_eq!(
        event_log_count(
            &h,
            |event| matches!(event,Event::HarnessNotice(n) if n.message.contains("routing queue is full"))
        ),
        1
    );
    h.session_runtime.current_session_generation = h
        .session_runtime
        .current_session_generation
        .saturating_next();
    consume_wake(&mut h);
    assert!(facts(&h).is_empty());
    emit(&mut h, &id, "new", Instant::now());
    h.shutdown().expect("drain");
    assert_eq!(facts(&h), ["new"]);
}

/// A disconnected result channel is not an unknown target. The exit wake
/// retires the charged head and the next cold lookup gets a new worker.
#[cfg(panic = "unwind")]
#[test]
fn message_probe_lost_worker_rejects_only_its_head() {
    let td = TempDir::new().expect("root");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    bridge(&mut h);
    let owner =
        Arc::new(tau_core::SemanticPersistenceOwner::new(Default::default()).expect("reader"));
    owner.bind_agent_load_policy(|_| panic!("simulate lost reader"));
    let _original = cold_view(&mut h, &id, owner);
    emit(&mut h, &id, "lost", Instant::now());
    emit(
        &mut h,
        &crate::parse_agent_id("unknown"),
        "next",
        Instant::now(),
    );
    consume_wake(&mut h);
    assert!(facts(&h).is_empty());
    assert!(event_log_events(&h).iter().any(|event| matches!(event,Event::HarnessNotice(n) if n.message.contains("identity worker stopped"))));
    consume_wake(&mut h);
    assert_eq!(facts(&h), ["next"]);
}

/// Shutdown drains a warm canonical interception and the cold completion
/// behind it into their original journals before releasing either writer.
#[test]
fn message_probe_shutdown_keeps_already_routed_must_pass_facts() {
    let td = TempDir::new().expect("root");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    bridge(&mut h);
    connect_test_tool(&mut h, "accept-interceptor");
    h.handle_extension_event(
        "accept-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    emit(
        &mut h,
        &crate::parse_agent_id("missing"),
        "cold",
        Instant::now(),
    );
    emit(&mut h, &id, "warm", Instant::now());
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    assert!(facts(&h).is_empty());
    h.shutdown().expect("drain");
    assert_eq!(facts(&h), ["warm", "cold"]);
    drop(h);
    let resumed =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let session = resumed
        .session_runtime
        .store
        .session_events("s1")
        .expect("session replay");
    let agent = resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("agent replay");
    let key = |event: &Event| match event {
        Event::MessageDelivered(fact) => Some(fact.message_id.as_str().to_owned()),
        _ => None,
    };
    assert_eq!(
        session
            .iter()
            .filter_map(|r| key(&r.event))
            .collect::<Vec<_>>(),
        ["cold"]
    );
    assert_eq!(
        agent
            .iter()
            .filter_map(|r| key(&r.event))
            .collect::<Vec<_>>(),
        ["warm"]
    );
}
