//! Local agent-message occurrence timing, authority, and replay regressions.

use tau_proto::{AgentMessageKind, AgentMessageReceived};

use super::dispatch::{event_log_count, provider_text_response, provider_tool_response};
use super::main_agent::{finish_test_peer_selection, observe_test_peer};
use super::*;

/// The model-visible host boundary forwards advice on exact local, local
/// entrypoint and both remote routes; network sends carry only the duration.
#[test]
fn peer_delivery_advice_host_routes_preserve_source_duration() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    configure_main_role(&mut h, "engineer");
    h.config
        .accepted_harness_settings
        .inter_session
        .review_direct_messages = false;
    let delay = Some(Duration::MAX);
    crate::InternalToolHost::new(&mut h)
        .publish_agent_message(&cid, target.to_string(), "exact-local".into(), delay)
        .expect("local");
    crate::InternalToolHost::new(&mut h)
        .publish_local_peer_message(
            &cid,
            "local-entry".into(),
            "local-call".into(),
            ToolName::new("message"),
            tau_proto::ToolType::Function,
            Default::default(),
            delay,
        )
        .expect("entrypoint");
    let session = "advice-peer".parse().expect("session");
    let (_registration, peer) = observe_test_peer(&mut h, td.path(), &session, None, false, 2);
    let main_cid =
        h.agent_runtime.agent_registry.agent_routes[h.main_agent_id().expect("main")].clone();
    for (call, recipient) in [
        (
            "remote-bare",
            tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
        ),
        (
            "remote-exact",
            tau_proto::ExternalAgentMessageRecipient::Exact("remote-main".parse().expect("agent")),
        ),
    ] {
        let call_id: ToolCallId = call.into();
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), main_cid.clone());
        crate::InternalToolHost::new(&mut h)
            .publish_external_agent_message(
                &main_cid,
                session.clone(),
                recipient,
                "remote-body".into(),
                call_id,
                ToolName::new("message"),
                tau_proto::ToolType::Function,
                tau_proto::CborValue::Null,
                delay,
            )
            .expect("remote send");
        finish_test_peer_selection(&mut h);
    }
    let submitted = peer.join().expect("peer submissions");
    assert_eq!(submitted.len(), 2);
    assert!(
        submitted
            .iter()
            .all(|request| request.delivery_delay == delay)
    );
    assert_eq!(h.peer_messaging.pending_external_message_auth.len(), 2);
    assert!(
        h.peer_messaging
            .pending_external_message_auth
            .values()
            .all(|pending| pending.delivery_delay == delay)
    );
    let received = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentMessageReceived(message) => Some(message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(received.len(), 2);
    assert!(
        received
            .iter()
            .all(|message| message.delivery_delay == delay)
    );
    h.shutdown().expect("shutdown");
}

/// Construct one typed occurrence; payload and timing remain separate.
fn receive(target: &AgentId, body: &str, delay: Duration) -> AgentMessageReceived {
    AgentMessageReceived {
        delivery_delay: Some(delay),
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: body.parse().expect("message id"),
        sender_id: "sender".parse().expect("sender"),
        sender_session_id: None,
        cli_origin: None,
        recipient_id: target.clone(),
        kind: AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: body.into(),
    }
}

/// A flush inside deadline dispatch needs a later scan. Moving away from
/// its branch before that scan must not leave a permanently due deadline.
#[test]
fn deferred_flush_does_not_rearm_off_branch_wake() {
    use crate::agent::WorkWaitCut;

    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    h.publish_agent_delivery_with_advice(
        &cid,
        target.to_string(),
        "off-branch".into(),
        AgentMessageKind::Message,
        Some(Duration::MAX),
    )
    .expect("message");
    h.agent_runtime.agent_watch.work_wait_cut = Some(WorkWaitCut::Before(Instant::now()));
    h.flush_pending_input(&cid);
    h.agent_runtime.agent_watch.work_wait_cut = None;
    let cut = h.next_notification_delivery_deadline().expect("flush cut");
    let agent = h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent");
    assert!(agent.dispatch.pending_message_wakes[0].node_id.is_some());
    agent.identity.head = None;
    h.process_runtime_deadlines_at(cut);
    assert_eq!(h.next_notification_delivery_deadline(), None);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
}

/// Manual activation delivers already-admitted pull-only agent messages exactly
/// once without rewriting their durable advice or future source policy.
#[test]
fn empty_submit_flushes_pull_only_agent_message() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    h.publish_agent_delivery_with_advice(
        &cid,
        target.to_string(),
        "manual-agent-input".into(),
        AgentMessageKind::Message,
        Some(Duration::MAX),
    )
    .expect("message");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    h.flush_pending_input(&cid);
    h.flush_pending_input(&cid);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    let prompt = read_nth_prompt_created(&h, 0);
    assert!(
        serde_json::to_string(&prompt)
            .expect("prompt")
            .contains("manual-agent-input")
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .is_empty()
    );
    h.handle_provider_response_finished(provider_text_response(
        &prompt.agent_prompt_id,
        target.clone(),
        "done",
    ))
    .expect("finish");
    h.publish_agent_delivery_with_advice(
        &cid,
        target.to_string(),
        "future-agent-input".into(),
        AgentMessageKind::Message,
        Some(Duration::MAX),
    )
    .expect("future message");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
}

/// Local occurrence creation honors source advice and a due trigger coalesces
/// every selected-branch input, including passive and future watch content.
#[test]
fn agent_delivery_advice_local_coalesces_without_early_wake() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    for (body, delay, kind) in [
        ("local-passive", Duration::MAX, AgentMessageKind::Message),
        (
            "watch-future",
            Duration::from_secs(3600),
            AgentMessageKind::WatchResponse,
        ),
    ] {
        h.publish_agent_delivery_with_advice(
            &cid,
            target.to_string(),
            body.into(),
            kind,
            Some(delay),
        )
        .expect("local message");
    }
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    h.publish_agent_delivery_with_advice(
        &cid,
        target.to_string(),
        "local-due".into(),
        AgentMessageKind::Message,
        Some(Duration::ZERO),
    )
    .expect("due local message");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 0)).expect("prompt");
    for body in ["local-passive", "watch-future", "local-due"] {
        assert!(prompt.contains(body), "missing {body}");
    }
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .is_empty()
    );
}

/// Interception cannot restart the receipt clock or dispatch before canonical
/// admission. The expired occurrence becomes runnable only after Pass.
#[test]
fn agent_delivery_advice_interception_preserves_receipt() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    connect_test_tool(&mut h, "message-interceptor");
    h.handle_extension_event(
        "message-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("interceptor");
    h.publish_agent_receive_at(
        receive(&target, "expired-message", Duration::from_secs(30)),
        Instant::now() - Duration::from_secs(60),
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentMessageReceived(_))),
        0
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    h.handle_extension_event(
        "message-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentMessageReceived(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
}

/// Re-observing a committed occurrence cannot reset its clock, re-arm a later
/// occurrence, or publish another activation observation.
#[test]
fn agent_delivery_advice_duplicate_commit_preserves_wake_owner() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    let first = receive(&target, "first-future", Duration::from_secs(3600));
    h.publish_agent_receive_at(first.clone(), Instant::now());
    h.publish_agent_receive_at(
        receive(&target, "second-future", Duration::from_secs(7200)),
        Instant::now(),
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(target.as_str())
        .expect("records");
    let record = records.iter().find(|record| matches!(
        &record.event, Event::AgentMessageReceived(message) if message.message_id == first.message_id
    )).expect("first occurrence");
    let tree = h
        .session_runtime
        .agent_store
        .agent(target.as_str())
        .expect("tree");
    let outcome = tau_core::AgentAppendOutcome {
        observation_id: record.observation_id,
        seq: record.seq,
        folded_node_id: tree.node_for_durable_event_seq(record.seq),
        selected_head_id: tree.head(),
    };
    let schedules = || {
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .iter()
            .map(|wake| wake.delivery_schedule.clone())
            .collect::<Vec<_>>()
    };
    let before = schedules();
    let event_count = event_log_events(&h).len();
    h.activate_received_agent_message(
        &first,
        Some(&outcome),
        Some(Instant::now() - Duration::from_secs(86_400)),
    );
    assert_eq!(event_log_events(&h).len(), event_count);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .iter()
            .map(|wake| wake.delivery_schedule.clone())
            .collect::<Vec<_>>(),
        before
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
}

/// Startup publication retains receipt timing while lifecycle facts are held.
/// Installing the runtime must not restart the clock or replace the start
/// operation's independent initial-inference authority.
#[test]
fn agent_delivery_advice_survives_pending_start() {
    for peer_input in [false, true] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        connect_test_tool(&mut h, "start-advice-interceptor");
        h.handle_extension_event(
            "start-advice-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![
                    EventSelector::Exact(tau_proto::EventName::AGENT_STARTED),
                    EventSelector::Exact(tau_proto::EventName::SESSION_AGENT_LOADED),
                ],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("interceptor");
        let pending_id = h
            .enqueue_internal_start_agent_request_without_draining(StartAgentRequest {
                trusted_internal_spans: Vec::new(),
                query_id: "start-advised-message".to_owned(),
                instruction: "initial-task".to_owned(),
                role: Some("engineer".to_owned()),
                input_stats: tau_proto::ToolUseStats::default(),
                tool_call_id: None,
                task_name: None,
                parent_agent: None,
            })
            .expect("reserve start");
        h.drain_pending_start_agent_requests()
            .expect("accept start");
        let target = crate::parse_agent_id(&pending_id);
        let receipt = Instant::now() - Duration::from_secs(60);
        h.handle_extension_event(
            "start-advice-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("commit creation");
        if peer_input {
            h.config
                .accepted_harness_settings
                .inter_session
                .review_direct_messages = false;
            let peer = crate::test_connection_id("pending-peer");
            h.peer_messaging.external_message_peers.insert(peer.clone());
            assert!(
                h.complete_external_agent_message_auth(
                    peer,
                    h.session_runtime.current_session_generation,
                    tau_proto::ExternalAgentMessageRequest {
                        delivery_delay: Some(Duration::from_secs(30)),
                        request_id: "pending-peer".to_owned(),
                        message_id: "pending-input".parse().expect("message"),
                        capability: "authenticated".to_owned(),
                        sender_session_id: "remote".parse().expect("session"),
                        sender_id: "sender".parse().expect("sender"),
                        recipient_session_id: h.session_runtime.current_session_id.clone(),
                        recipient: tau_proto::ExternalAgentMessageRecipient::Exact(target.clone()),
                        kind: AgentMessageKind::Message,
                        sender_notice: None,
                        message: "pending-input".into(),
                    },
                    Ok(()),
                    receipt,
                )
                .is_none()
            );
        } else {
            h.publish_agent_receive_at(
                receive(&target, "pending-input", Duration::from_secs(30)),
                receipt,
            );
        }
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            0
        );
        h.handle_extension_event(
            "start-advice-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("commit membership");
        let first = read_nth_prompt_created(&h, 0);
        let prompt = serde_json::to_string(&first).expect("prompt");
        assert!(prompt.contains("initial-task"));
        // The start owner may already own its immutable cut. If receive
        // publication follows that cut, finishing the explicit first
        // turn must run the expired input without waiting another
        // thirty seconds.
        if !prompt.contains("pending-input") {
            h.handle_provider_response_finished(provider_text_response(
                &first.agent_prompt_id,
                target,
                "initial task complete",
            ))
            .expect("initial response");
            let next = serde_json::to_string(&read_nth_prompt_created(&h, 1)).expect("next prompt");
            assert!(next.contains("pending-input"));
        }
    }
}

/// A native tool-result continuation includes passive and future agent messages
/// without turning their advice into a not-before constraint.
#[test]
fn agent_delivery_advice_coalesces_into_native_continuation() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    h.publish_agent_receive_at(
        receive(&target, "initial-work", Duration::ZERO),
        Instant::now(),
    );
    let first = read_nth_prompt_created(&h, 0);
    for (body, delay) in [
        ("passive-continuation", Duration::MAX),
        ("future-continuation", Duration::from_secs(3600)),
    ] {
        h.publish_agent_receive_at(receive(&target, body, delay), Instant::now());
    }
    h.handle_provider_response_finished(provider_tool_response(
        &first,
        "delivery-tool",
        "unregistered_delivery_tool",
        CborValue::Map(Vec::new()),
    ))
    .expect("tool response");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 1)).expect("prompt");
    assert!(prompt.contains("passive-continuation"));
    assert!(prompt.contains("future-continuation"));
}

/// A finite advice overflow refuses local publication before either sent or
/// received projection; it must never silently become pull-only.
#[test]
fn agent_delivery_advice_overflow_has_no_projection() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    assert!(
        h.publish_agent_delivery_with_advice(
            &cid,
            target.to_string(),
            "overflow".into(),
            AgentMessageKind::Message,
            Some(Duration::MAX - Duration::from_nanos(1)),
        )
        .is_err()
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(
            e,
            Event::AgentMessageSent(_) | Event::AgentMessageReceived(_)
        )),
        0
    );
}

/// Finite advice cannot promote an initial, permanently passive watch snapshot
/// into activation authority, even though the canonical observation is
/// retained.
#[test]
fn agent_delivery_advice_does_not_activate_initial_watch() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    let mut message = receive(&target, "initial-watch", Duration::ZERO);
    message.kind = AgentMessageKind::WatchWorkStatus;
    message.watch_work_status = Some(tau_proto::AgentWatchWorkStatusNotification {
        session_id: h.session_runtime.current_session_id.clone(),
        subscription_id: "watch".to_owned(),
        status_epoch: tau_proto::AgentWorkStatusEpoch::from_raw(1),
        work_status: tau_proto::WorkStatusSnapshot::new(
            tau_proto::AgentWorkStatusPhase::Working,
            Some("working".to_owned()),
        )
        .expect("status"),
        initial: true,
    });
    h.publish_agent_receive_at(message, Instant::now());
    h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(60));
    h.try_advance_queue();
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentMessageReceived(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .is_empty()
    );
}

/// Cold replay keeps pull-only context passive while uncovered finite input
/// retains the existing immediately-ready recovery behavior.
#[test]
fn agent_delivery_advice_cold_replay_preserves_passivity() {
    for delay in [Duration::MAX, Duration::from_secs(3600)] {
        let td = TempDir::new().expect("temp");
        let target;
        {
            let mut h = quiet_provider_harness(td.path()).expect("harness");
            let cid = ensure_test_user_agent(&mut h);
            target = durable_agent_id_for_conversation(&h, &cid);
            h.publish_agent_receive_at(receive(&target, "retained-input", delay), Instant::now());
            assert_eq!(
                event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
                0
            );
            h.shutdown().expect("flush");
        }
        let mut h = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("resume");
        h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(86_400));
        h.try_advance_queue();
        let count = event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_)));
        if delay == Duration::MAX {
            assert_eq!(count, 0);
            h.publish_agent_receive_at(
                receive(&target, "restart-trigger", Duration::ZERO),
                Instant::now(),
            );
        } else {
            assert_eq!(count, 1);
        }
        let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 0)).expect("prompt");
        assert!(prompt.contains("retained-input"));
    }
}
