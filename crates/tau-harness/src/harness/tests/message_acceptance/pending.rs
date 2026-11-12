//! Current scheduler ownership through the configured bridge protocol.

use tau_proto::{MessagePendingOutcome as Pending, MessagePendingRequest};

use super::*;
use crate::agent::PendingCancel;
use crate::harness::start_coordinator::StartPhase;

/// Query through real ingress and inspect only the requester-directed result.
fn query(
    h: &mut Harness,
    frames: &Arc<Mutex<Vec<RoutedFrame>>>,
    source: &str,
    target: &AgentId,
) -> Pending {
    h.handle_extension_message(
        &crate::test_connection_id(source),
        HarnessInputMessage::MessagePendingRequest(MessagePendingRequest {
            request_id: "snapshot".to_owned(),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: target.clone(),
        }),
    )
    .expect("query ingress");
    frames
        .lock()
        .expect("frames")
        .iter()
        .rev()
        .find_map(|frame| match &frame.frame {
            HarnessOutputMessage::MessagePendingResult(result) => Some(result.outcome.clone()),
            _ => None,
        })
        .expect("directed snapshot")
}

/// Build the expected stable ID set without implying provider consumption.
fn snapshot(ids: &[&str]) -> Pending {
    Pending::Snapshot {
        message_ids: ids
            .iter()
            .map(|id| tau_proto::MessageFactId::new(*id))
            .collect(),
    }
}

/// Passive/future inputs count once, caller claims cannot choose a publisher,
/// and selection frees ownership without deleting retained acceptance evidence.
#[test]
fn pending_snapshot_is_scoped_unique_and_reconciles_selection() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let other = connect_ready_configured_extension(
        &mut h,
        "other-bridge",
        "other",
        tau_proto::ClientKind::Tool,
    );
    h.extensions
        .entries
        .get_mut("other-bridge")
        .expect("other")
        .peer_capabilities = [tau_proto::PeerCapability::MessageBridge]
        .into_iter()
        .collect();
    for (id, delay) in [
        ("future", Duration::from_secs(3600)),
        ("passive", Duration::MAX),
    ] {
        let mut input = request(&h, &target, id);
        input.report.message_id = tau_proto::MessageFactId::new(id);
        input.report.delivery_delay = Some(delay);
        submit(&mut h, input.clone());
        input.request_id = format!("{id}-retry");
        submit(&mut h, input);
    }
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&["future", "passive"])
    );
    assert!(
        !other
            .lock()
            .expect("frames")
            .iter()
            .any(|frame| matches!(frame.frame, HarnessOutputMessage::MessagePendingResult(_))),
        "results must not broadcast"
    );
    assert_eq!(
        query(&mut h, &other, "other-bridge", &target),
        snapshot(&[])
    );
    let mut trigger = request(&h, &target, "due");
    trigger.report.message_id = tau_proto::MessageFactId::new("due");
    trigger.report.delivery_delay = Some(Duration::ZERO);
    submit(&mut h, trigger);
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&[])
    );
    let mut duplicate = request(&h, &target, "after-selection");
    duplicate.report.message_id = tau_proto::MessageFactId::new("passive");
    duplicate.report.delivery_delay = Some(Duration::MAX);
    submit(&mut h, duplicate);
    assert_eq!(
        outcome(&frames, "after-selection"),
        Some(Outcome::Accepted { duplicate: true })
    );
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&[])
    );
}

/// Reconnect and cold reconstruction retain passive ownership; pruning raw
/// history cannot make an accepted scheduler obligation disappear.
#[test]
fn pending_snapshot_survives_restart_reconnect_and_hot_history_eviction() {
    let tmp = TempDir::new().expect("tempdir");
    let target;
    {
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        target = ensure_test_user_agent(&mut h);
        bridge(&mut h);
        let mut input = request(&h, &target, "passive");
        input.report.delivery_delay = Some(Duration::MAX);
        submit(&mut h, input);
        h.shutdown().expect("flush");
    }
    let mut h =
        quiet_provider_harness_with_start_reason(tmp.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let frames = bridge(&mut h);
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&["stable-message"])
    );
    h.session_runtime
        .agent_store
        .evict_agent_history(&target, None)
        .expect("evict raw cache");
    assert!(matches!(
        h.session_runtime.agent_store.agent_events(&target),
        Err(tau_core::AgentStoreError::HistoryNotResident { .. })
    ));
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&["stable-message"])
    );
    let reconnected = connect_ready_configured_extension(
        &mut h,
        "replacement-bridge",
        "gccp",
        tau_proto::ClientKind::Tool,
    );
    h.extensions
        .entries
        .get_mut("replacement-bridge")
        .expect("replacement")
        .peer_capabilities = [tau_proto::PeerCapability::MessageBridge]
        .into_iter()
        .collect();
    assert_eq!(
        query(&mut h, &reconnected, "replacement-bridge", &target),
        snapshot(&["stable-message"])
    );
}

/// Missing recipients and stale authority are not empty snapshots. Neither
/// request path starts or loads an agent to answer reconciliation.
#[test]
fn pending_snapshot_rejects_stale_scope_and_preserves_unknown() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    assert!(matches!(
        query(
            &mut h,
            &frames,
            "accept-bridge",
            &crate::parse_agent_id("missing")
        ),
        Pending::Unknown { .. }
    ));
    let admission = h.current_extension_frame_admission();
    let request = MessagePendingRequest {
        request_id: "stale".to_owned(),
        session_id: h.session_runtime.current_session_id.clone(),
        agent_id: target.clone(),
    };
    h.session_runtime.current_session_generation = h
        .session_runtime
        .current_session_generation
        .saturating_next();
    h.handle_message_pending_request(
        &crate::test_connection_id("accept-bridge"),
        request,
        admission,
    );
    assert!(frames.lock().expect("frames").iter().any(|frame| matches!(
        &frame.frame, HarnessOutputMessage::MessagePendingResult(result)
        if result.request_id == "stale" && matches!(result.outcome, Pending::Rejected { .. })
    )));
    h.extensions
        .entries
        .get_mut("accept-bridge")
        .expect("bridge")
        .peer_capabilities
        .clear();
    assert!(matches!(
        query(&mut h, &frames, "accept-bridge", &target),
        Pending::Rejected { .. }
    ));
}

/// Sibling selection cannot discharge dormant input. The snapshot covers all
/// loaded branches, and only a checkpoint through the owning branch frees it.
#[test]
fn pending_snapshot_tracks_dormant_branches_without_provider_send() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let mut input = request(&h, &target, "branch");
    input.report.delivery_delay = Some(Duration::MAX);
    submit(&mut h, input);
    let cid = h.agent_runtime.agent_registry.agent_routes[&target].clone();
    let branch = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("input head");
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: target.clone(),
            head: tau_proto::AgentHead::Root,
        }),
    );
    h.publish_for_agent(
        &cid,
        Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
            discovery_context: None,
            agent_id: target.clone(),
            text: "sibling context".to_owned(),
            inference_activation: false,
            message_class: tau_proto::PromptMessageClass::Internal,
        }),
    );
    let sibling = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("sibling head");
    h.acknowledge_message_wakes_through(&cid, tau_proto::AgentHead::Node(sibling));
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&["stable-message"])
    );
    h.acknowledge_message_wakes_through(&cid, tau_proto::AgentHead::Node(branch));
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&[])
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        0
    );
}

/// No-model retirement frees current capacity without claiming consumption or
/// deleting canonical input. Unknown lifecycle state remains a separate result.
#[test]
fn pending_snapshot_no_model_retirement_does_not_require_provider_send() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    let mut input = request(&h, &target, "future");
    input.report.delivery_delay = Some(Duration::from_secs(60));
    submit(&mut h, input);
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&["stable-message"])
    );
    h.provider_runtime.model_info.clear();
    h.config.selected_model = None;
    h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(120));
    h.try_advance_queue();
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&[])
    );
    assert_eq!(canonical_count(&h), 1);
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        0
    );
}

/// A query can overtake an intercepted submission. Such a snapshot says nothing
/// about unresolved acceptance; later committed input must still be charged.
#[test]
fn pending_snapshot_does_not_settle_unresolved_acceptance() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    connect_test_tool(&mut h, "pending-interceptor");
    h.handle_extension_event(
        "pending-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    let mut input = request(&h, &target, "unresolved");
    input.report.delivery_delay = Some(Duration::MAX);
    submit(&mut h, input);
    assert_eq!(outcome(&frames, "unresolved"), None);
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&[])
    );
    h.handle_extension_event(
        "pending-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
    assert_eq!(
        outcome(&frames, "unresolved"),
        Some(Outcome::Accepted { duplicate: false })
    );
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&["stable-message"])
    );
}

/// A committed checkpoint retires selected input before pending cancellation
/// prevents provider materialization. Reconciliation must not imply a send.
#[test]
fn pending_snapshot_checkpoint_cancellation_frees_without_provider_send() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let target = ensure_test_user_agent(&mut h);
    let frames = bridge(&mut h);
    connect_test_tool(&mut h, "checkpoint-interceptor");
    h.handle_extension_event(
        "checkpoint-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept checkpoint");
    let mut input = request(&h, &target, "selected");
    input.report.delivery_delay = Some(Duration::ZERO);
    submit(&mut h, input);
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&["stable-message"])
    );
    // Install the existing between-responses cancellation owner at the held
    // checkpoint cut. Initial idle UI cancellation is a separate policy.
    let cid = h.agent_runtime.agent_registry.agent_routes[&target].clone();
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .pending_cancel = Some(PendingCancel {
        requester_client_id: crate::test_connection_id(HARNESS_CONNECTION_ID),
        agent_prompt_id: None,
        reason: "cancel at checkpoint cut".to_owned(),
    });
    h.handle_extension_event(
        "checkpoint-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit checkpoint");
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&[])
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::AgentInferenceDispatchStarted(_)
        )),
        1
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        0
    );
}

/// Accepted pending-start ownership is inspectable without installing or
/// loading the recipient, and a closed startup does not look like delivery.
#[test]
fn pending_snapshot_includes_existing_pending_start_owner() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let frames = bridge(&mut h);
    connect_test_tool(&mut h, "start-interceptor");
    h.handle_extension_event(
        "start-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::AGENT_STARTED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept start");
    let id = h
        .enqueue_internal_start_agent_request_without_draining(StartAgentRequest {
            trusted_internal_spans: Vec::new(),
            query_id: "pending-snapshot-start".to_owned(),
            instruction: "start task".to_owned(),
            role: Some("engineer".to_owned()),
            input_stats: tau_proto::ToolUseStats::default(),
            tool_call_id: None,
            task_name: None,
            parent_agent: None,
        })
        .expect("reserve");
    h.drain_pending_start_agent_requests()
        .expect("accept start");
    let target = crate::parse_agent_id(&id);
    assert!(
        !h.agent_runtime
            .agent_registry
            .agent_routes
            .contains_key(&target)
    );
    assert_eq!(
        query(&mut h, &frames, "accept-bridge", &target),
        snapshot(&[])
    );
    let operation = h
        .agent_runtime
        .agent_registry
        .start_coordinator
        .operations
        .values_mut()
        .find(|operation| operation.pending.agent_id == id)
        .expect("start owner");
    operation.phase = StartPhase::ClosingFailure;
    assert!(matches!(
        query(&mut h, &frames, "accept-bridge", &target),
        Pending::Unknown { .. }
    ));
}
