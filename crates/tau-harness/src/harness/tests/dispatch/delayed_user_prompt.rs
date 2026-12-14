//! Harness admission and replay coverage for delayed direct user input.

use super::*;

/// Submit an advised occurrence at a controlled receipt, without sleeping.
fn submit_advised_ui(
    h: &mut Harness,
    agent_id: &tau_proto::AgentId,
    text: &str,
    delay: Duration,
    received_at: Instant,
) {
    h.handle_authenticated_ui_prompt_submitted_at(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: Some(tau_proto::UiPromptDelivery::Delay(delay)),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: agent_id.clone(),
            text: text.to_owned(),
            literal: true,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
        received_at,
    )
    .expect("submit advised UI input");
}

/// An idle target must honor finite advice, then coalesce all eligible queued
/// input when an independent occurrence becomes due.
#[test]
fn source_delivery_ui_coalesces_passive_and_future_prompts() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let received_at = Instant::now();
    submit_advised_ui(&mut h, &id, "passive-input", Duration::MAX, received_at);
    submit_advised_ui(
        &mut h,
        &id,
        "future-input",
        Duration::from_secs(3600),
        received_at,
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    submit_advised_ui(&mut h, &id, "due-input", Duration::ZERO, received_at);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 0)).expect("prompt");
    for text in ["passive-input", "future-input", "due-input"] {
        assert!(prompt.contains(text), "missing {text}");
    }
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
}

/// A native post-tool continuation already has an activation reason and pulls
/// passive/future input without waiting for those inputs to become due.
#[test]
fn source_delivery_ui_coalesces_into_tool_continuation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_ui(&mut h, &id, "first-input");
    let first = read_nth_prompt_created(&h, 0);
    submit_advised_ui(
        &mut h,
        &id,
        "passive-continuation",
        Duration::MAX,
        Instant::now(),
    );
    submit_advised_ui(
        &mut h,
        &id,
        "future-continuation",
        Duration::from_secs(3600),
        Instant::now(),
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    // Even a rejected tool call owns a native result continuation.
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

/// The minimum interval belongs to the receiving agent, not the input or the
/// session.
#[test]
fn turn_floor_coalesces_late_input_without_pacing_another_agent() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    h.config
        .accepted_harness_settings
        .agent_timing
        .min_turn_time = Duration::from_secs(1);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_ui(&mut h, &id, "first");
    let first = read_nth_prompt_created(&h, 0);
    let route = h.provider_runtime.model_routes[&first.model].clone();
    let before = Instant::now();
    h.process_provider_response_finished_report(
        &route,
        provider_text_response(&first.agent_prompt_id, id.clone(), "done"),
        None,
    );
    let deadline = h
        .next_turn_floor()
        .expect("real provider response starts floor");
    assert!(deadline >= before + Duration::from_secs(1));
    submit_advised_ui(&mut h, &id, "immediate-owner", Duration::ZERO, before);
    let other = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let other_id = durable_agent_id_for_conversation(&h, &other);
    finish_test_agent_context_wait(&mut h, &other_id);
    submit_ui(&mut h, &other_id, "independent");
    assert_eq!(read_nth_prompt_created(&h, 1).agent_id, other_id);
    // Pause the reader after slot admission but before it can post its wake
    // to the control FIFO. The deadline must account for this frame too.
    connect_test_client_with_origin(
        &mut h,
        "floor-ui",
        tau_proto::ClientKind::Ui,
        ConnectionOrigin::Socket,
    );
    let late = Event::UiPromptSubmitted(UiPromptSubmitted {
        response_schema: None,
        delivery_delay: Some(tau_proto::UiPromptDelivery::Delay(Duration::MAX)),
        session_id: h.session_runtime.current_session_id.clone(),
        agent_id: id.clone(),
        text: "late-passive".to_owned(),
        literal: true,
        message_class: tau_proto::PromptMessageClass::User,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
    });
    let (admitted, release_wake) = h.runtime_io.component_ingress.pause_next_wake_for_test();
    let ingress = h.runtime_io.component_ingress_tx.clone();
    let reader = std::thread::spawn(move || {
        ingress.send_for_test(HarnessEvent::from_connection_observed_at_for_test(
            crate::test_connection_id("floor-ui"),
            HarnessInputMessage::Emit(tau_proto::Emit::new(late)),
            before + Duration::from_millis(500),
        ))
    });
    admitted
        .recv_timeout(Duration::from_secs(2))
        .expect("late frame occupies slot");
    h.process_runtime_deadlines_at(deadline - Duration::from_nanos(1));
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
    h.process_runtime_deadlines_at(deadline);
    release_wake.send(()).expect("release socket reader");
    reader
        .join()
        .expect("socket reader")
        .expect("post ingress wake");
    drive_turn_floor(&mut h, deadline);
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 2)).expect("prompt");
    for text in ["immediate-owner", "late-passive"] {
        assert_eq!(prompt.matches(text).count(), 1);
    }
}

/// Even an instant native tool result must leave the next inference cut open.
#[test]
fn turn_floor_pulls_late_passive_input_into_tool_continuation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    h.config
        .accepted_harness_settings
        .agent_timing
        .min_turn_time = Duration::from_secs(1);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_ui(&mut h, &id, "first");
    let first = read_nth_prompt_created(&h, 0);
    let route = h.provider_runtime.model_routes[&first.model].clone();
    h.process_provider_response_finished_report(
        &route,
        provider_tool_response(
            &first,
            "fast-tool",
            "unregistered_delivery_tool",
            CborValue::Map(Vec::new()),
        ),
        None,
    );
    let deadline = h.next_turn_floor().expect("tool response floor");
    submit_advised_ui(
        &mut h,
        &id,
        "late-tool-input",
        Duration::MAX,
        Instant::now(),
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    drive_turn_floor(&mut h, deadline);
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 1)).expect("prompt");
    assert_eq!(prompt.matches("late-tool-input").count(), 1);
}

/// Already-expired source advice uses receipt, rather than starting a fresh
/// delay after UI admission. Near-MAX overflow rejects rather than becoming
/// passive.
#[test]
fn source_delivery_ui_uses_receipt_and_rejects_finite_overflow() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_advised_ui(
        &mut h,
        &id,
        "overflow-input",
        Duration::MAX - Duration::from_nanos(1),
        Instant::now(),
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    submit_advised_ui(
        &mut h,
        &id,
        "expired-input",
        Duration::from_secs(30),
        Instant::now() - Duration::from_secs(60),
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
}

/// Canonical passive prompt facts stay passive across cold replay, while an
/// uncovered finite occurrence recovers immediately without a new full delay.
#[test]
fn source_delivery_ui_replay_preserves_activation_authority() {
    for (delay, expected) in [(Duration::MAX, 0), (Duration::from_secs(3600), 1)] {
        let td = TempDir::new().expect("tempdir");
        {
            let mut h = quiet_provider_harness(td.path()).expect("harness");
            let cid = ensure_test_user_agent(&mut h);
            let id = durable_agent_id_for_conversation(&h, &cid);
            submit_advised_ui(&mut h, &id, "replayed-input", delay, Instant::now());
            // Persist at a writable cut without claiming a provider request.
            h.fold_pending_prompts_as_steered(&cid);
            assert_eq!(
                event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
                0
            );
            assert!(event_log_events(&h).iter().any(|e| matches!(e,
                Event::AgentPromptSteered(p) if p.text == "replayed-input"
                    && p.inference_activation == (expected == 1))));
            h.shutdown().expect("flush");
        }
        let mut h = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("resume");
        h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(86_400));
        h.try_advance_queue();
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            expected
        );
    }
}

/// Submit through authenticated UI admission rather than manufacturing
/// provenance.
fn submit_ui(h: &mut Harness, agent_id: &tau_proto::AgentId, text: &str) {
    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: agent_id.clone(),
            text: text.to_owned(),
            literal: true,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("submit authenticated UI input");
}

/// Read the accepted annotation, independently of submission versus steering.
fn accepted_delayed(h: &Harness, text: &str) -> bool {
    event_log_events(h)
        .iter()
        .find_map(|event| match event {
            Event::AgentPromptSubmitted(prompt) if prompt.text == text => Some(prompt.delayed),
            Event::AgentPromptSteered(prompt) if prompt.text == text => Some(prompt.delayed),
            _ => None,
        })
        .expect("prompt was admitted")
}

/// Queued input is annotated only for a completed visible response, including
/// commentary and retained canceled text; empty terminals do not qualify.
/// These cancellation-shaped terminals exercise classification, not
/// arbitration.
#[test]
fn delayed_ui_input_requires_completed_visible_response() {
    for (text, phase, stop_reason, expected) in [
        ("answer", None, tau_proto::ProviderStopReason::EndTurn, true),
        (
            "commentary",
            Some(tau_proto::MessagePhase::Commentary),
            tau_proto::ProviderStopReason::EndTurn,
            true,
        ),
        ("", None, tau_proto::ProviderStopReason::EndTurn, false),
        ("partial", None, tau_proto::ProviderStopReason::Error, true),
        ("", None, tau_proto::ProviderStopReason::Error, false),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        submit_ui(&mut h, &agent_id, "first");
        assert!(!accepted_delayed(&h, "first"));
        let first = read_nth_prompt_created(&h, 0);
        // Submission during a streamed response must still compare against its
        // completion, not against the first token.
        h.publish_event(
            None,
            Event::ProviderResponseUpdated(ProviderResponseUpdated {
                agent_prompt_id: first.agent_prompt_id.clone(),
                agent_id: agent_id.clone(),
                deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
                    output_index: 0,
                    text: "streaming".to_owned(),
                    phase,
                }],
                compaction: None,
                status: None,
                response_stats: None,
                originator: tau_proto::PromptOriginator::User,
            }),
        );
        submit_ui(&mut h, &agent_id, "queued");
        let mut response = provider_text_response(&first.agent_prompt_id, agent_id.clone(), text);
        response.stop_reason = stop_reason;
        if stop_reason == tau_proto::ProviderStopReason::Error {
            response.error = Some("cancelled".to_owned());
        }
        let ContextItem::Message(message) = &mut response.output_items[0] else {
            unreachable!()
        };
        message.phase = phase;
        h.handle_provider_response_finished(response)
            .expect("complete response");
        assert_eq!(accepted_delayed(&h, "queued"), expected, "{text:?}");

        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("records");
        let mut encoded = Vec::new();
        ciborium::into_writer(&records, &mut encoded).expect("encode durable facts");
        let records: Vec<tau_core::PersistedAgentEvent> =
            ciborium::from_reader(encoded.as_slice()).expect("decode durable facts");
        let replay = tau_core::AgentTree::from_events(agent_id.clone(), &records);
        let live = h
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("live tree");
        let live_context = crate::prompt::assemble_prompt_context_from(live, live.head()).context;
        let replay_context =
            crate::prompt::assemble_prompt_context_from(&replay, replay.head()).context;
        assert_eq!(live_context, replay_context);
        let rendered = serde_json::to_string(&live_context).expect("render context");
        assert_eq!(rendered.contains("delayed=\\\"true\\\""), expected);
    }
}

/// A response completed before submission must not annotate fresh input.
#[test]
fn delayed_ui_input_after_completed_response_is_unmarked() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    submit_ui(&mut h, &agent_id, "first");
    let first = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_text_response(
        &first.agent_prompt_id,
        agent_id.clone(),
        "already complete",
    ))
    .expect("finish before new input");
    submit_ui(&mut h, &agent_id, "fresh input");
    assert!(!accepted_delayed(&h, "fresh input"));
}

/// A completed private standalone summary is not a user-visible response,
/// even when its replacement contains nonempty assistant text.
#[test]
fn delayed_ui_input_waiting_for_private_compaction_is_unmarked() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    compaction::append_byte_fit_text(&mut h, &cid, "history to compact".to_owned());
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        h.session_runtime.current_session_id.clone(),
        Some(&agent_id),
    );
    let compact = read_nth_prompt_created(&h, 0);
    assert_eq!(
        compact.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    submit_ui(&mut h, &agent_id, "waiting for private summary");
    h.handle_provider_response_finished(standalone_compaction_success_response(
        &compact,
        "private assistant summary",
    ))
    .expect("complete private compaction");
    assert!(!accepted_delayed(&h, "waiting for private summary"));
}

/// Tool-only waiting and partial commentary must not imply a completed
/// response. The same captured pending input can be steered without gaining an
/// annotation.
#[test]
fn delayed_ui_input_steering_without_completed_response_is_unmarked() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    submit_ui(&mut h, &agent_id, "first");
    let first = read_nth_prompt_created(&h, 0);
    submit_ui(&mut h, &agent_id, "waiting");
    h.handle_provider_response_finished(provider_tool_response(
        &first,
        "tool-only",
        "unavailable_fixture_tool",
        tau_proto::CborValue::Map(Vec::new()),
    ))
    .expect("complete tool-only response");
    h.fold_pending_prompts_as_steered_with_completion(&cid, None);
    assert!(!accepted_delayed(&h, "waiting"));
}
