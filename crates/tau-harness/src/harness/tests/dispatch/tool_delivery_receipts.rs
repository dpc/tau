//! Receipt-anchored tool advice through real publication custody and
//! consumption.

use std::time::{Duration, Instant};

use tau_proto::{AgentMessageKind, ToolCallRef};

use super::*;

/// Start an opted-in, explicitly instant-background producer with an idle
/// owner.
fn start_source(h: &mut Harness, cid: &AgentId) {
    let connection = crate::test_connection_id("receipt-worker");
    connect_ready_configured_extension(
        h,
        "receipt-worker",
        "receipt-worker",
        tau_proto::ClientKind::Tool,
    );
    let mut spec = instant_background_test_tool_spec("receipt_work");
    spec.tags
        .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
    h.tool_routing.registry.register(&connection, spec.clone());
    h.prompt_coordination
        .prompt_runtime
        .tool_specs
        .insert(test_agent_prompt_id("sp-receipt-source"), vec![spec]);
    start_background_tool_and_finish_placeholder_turn(h, cid, "receipt-source", "receipt_work");
}

/// Interception and rejected semantic admission retain the original
/// authenticated report receipt for both partial and terminal advice. An
/// unrelated ready message can fold that source early, without leaving a second
/// timer wake.
#[test]
fn publication_retry_preserves_tool_receipt_and_opportunistic_inclusion() {
    for terminal in [false, true] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        start_source(&mut h, &cid);
        connect_test_tool(&mut h, "receipt-interceptor");
        let selector = if terminal {
            tau_proto::EventName::TOOL_BACKGROUND_RESULT
        } else {
            tau_proto::EventName::TOOL_OUTPUT_UPDATED
        };
        h.handle_extension_event(
            "receipt-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(selector)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("interceptor");
        let delay = Duration::from_secs(if terminal { 5 } else { 10 });
        let receipt = Instant::now() - delay + Duration::from_secs(2);
        let mut admission = h.current_extension_frame_admission();
        admission.received_at = receipt;
        let event = if terminal {
            Event::ToolResultReported(final_tool_result(
                "receipt-source",
                "receipt_work",
                "retained source",
            ))
        } else {
            Event::ToolOutputReported(tau_proto::ToolOutputReport {
                call_id: "receipt-source".into(),
                tool_name: ToolName::new("receipt_work"),
                sequence: 0,
                text: "retained source".into(),
                omitted_bytes: 0,
            })
        };
        h.handle_extension_event_inner_with_admission(
            &crate::test_connection_id("receipt-worker"),
            event,
            None,
            admission,
        )
        .expect("old receipt");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        assert!(h.next_notification_delivery_deadline().is_none());
        reject_next_semantic_admission(&h);
        h.handle_extension_event(
            "receipt-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("rejected canonical append");
        assert!(h.next_notification_delivery_deadline().is_none());
        if terminal {
            h.retry_retained_tool_terminals(&cid);
        } else {
            h.retry_tool_outputs(&cid);
        }
        assert!(
            h.runtime_io.publication.pending_intercept.is_none(),
            "retry must not reintercept"
        );
        assert_eq!(
            h.next_notification_delivery_deadline(),
            Some(receipt + delay)
        );
        let before = event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_)));
        h.publish_agent_delivery_with_advice(
            &cid,
            agent.to_string(),
            "independent input".into(),
            AgentMessageKind::Message,
            Some(Duration::ZERO),
        )
        .expect("early independent turn");
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            before + 1
        );
        h.process_runtime_deadlines_at(receipt + delay + Duration::from_secs(1));
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            before + 1
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records");
        let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold replay");
        assert_eq!(
            materialized_source_text(&cold)
                .matches("retained source")
                .count(),
            1
        );
    }
}

/// Direct consumption removes only its exact delayed notice. A retained notice
/// for the same display ID but another declaration/terminal remains passive and
/// cannot be accidentally consumed or converted into a late activation.
#[test]
fn direct_consumption_preserves_other_generation_notice_without_late_wake() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    start_source(&mut h, &cid);
    h.handle_extension_event_inner(
        &crate::test_connection_id("receipt-worker"),
        Event::ToolResultReported(final_tool_result("receipt-source", "receipt_work", "done")),
    )
    .expect("terminal");
    let deadline = h
        .next_notification_delivery_deadline()
        .expect("delayed notice");
    let old_call = ToolCallRef {
        declaration: tau_proto::ObservationId::random(),
        item_index: 0,
    };
    let old_terminal = tau_proto::ObservationId::random();
    h.queue_passive_background_completion_prompt_with_source(
        &cid,
        &"receipt-source".into(),
        Some(old_terminal),
        Some(old_call),
    );
    let before = event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_)));
    h.consume_wait_background_completion(&cid, &"receipt-source".into());
    h.process_runtime_deadlines_at(deadline + Duration::from_secs(1));
    let prompts = &h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts;
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].is_passive_background_completion());
    let correlation = prompts[0]
        .background_completion
        .as_ref()
        .expect("old correlation");
    assert_eq!(correlation.source_call, Some(old_call));
    assert_eq!(correlation.source_terminal, Some(old_terminal));
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        before
    );
}
