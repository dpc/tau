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

        assert_delayed_replay(&h, &agent_id, expected);
    }
}

fn assert_delayed_replay(h: &Harness, agent_id: &tau_proto::AgentId, expected: bool) {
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

/// The selected worker transcript includes extension-originated answers.
#[test]
fn delayed_ui_input_on_parented_worker() {
    for (text, expected) in [("worker answer", true), ("", false)] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        connect_ready_configured_extension(
            &mut h,
            "utils-ext",
            "utils-ext",
            tau_proto::ClientKind::Tool,
        );
        let parent = ensure_test_user_agent(&mut h);
        let mut query = ext_query("parented");
        query.parent_agent = Some(durable_agent_id_for_conversation(&h, &parent));
        h.handle_start_agent_request(&crate::test_connection_id("utils-ext"), query)
            .expect("start parented worker");
        let cid = ext_query_cid(&h, "parented").expect("worker");
        let id = durable_agent_id_for_conversation(&h, &cid);
        let first = read_nth_prompt_created(&h, 0);
        assert!(!first.originator.is_user());
        super::queued_user_prompt::queue(&mut h, &id, "follow up");
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .len(),
            1
        );
        let mut response = provider_text_response(&first.agent_prompt_id, id.clone(), text);
        response.originator = first.originator;
        h.handle_provider_response_finished(response)
            .expect("finish worker");
        h.process_runtime_deadlines_at(Instant::now());
        assert_eq!(accepted_delayed(&h, "follow up"), expected);
        assert_delayed_replay(&h, &id, expected);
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

/// Assert journal and provider order independently of replay matching live.
fn assert_ui_cohort(h: &Harness, agent_id: &tau_proto::AgentId, expected: &[(&str, bool, bool)]) {
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("prompt journal");
    let facts = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPromptSubmitted(p) => Some((
                p.text.as_str(),
                p.delayed,
                p.inference_activation,
                &p.submission_source,
            )),
            Event::AgentPromptSteered(p) => Some((
                p.text.as_str(),
                p.delayed,
                p.inference_activation,
                &p.submission_source,
            )),
            _ => None,
        })
        .filter(|(text, _, _, _)| expected.iter().any(|(wanted, _, _)| wanted == text))
        .map(|(text, delayed, activating, source)| {
            assert_eq!(*source, tau_proto::PromptSubmissionSource::HumanUi);
            (text, delayed, activating)
        })
        .collect::<Vec<_>>();
    assert_eq!(facts, expected);
    assert_eq!(
        event_log_count(h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
    let prompt =
        serde_json::to_string(&read_nth_prompt_created(h, 1).context).expect("prompt context");
    let mut rest = prompt.as_str();
    for (text, delayed, _) in expected {
        let marker = if *delayed { r#" delayed=\"true\""# } else { "" };
        let envelope = format!(r#" source=\"ui\"{marker}>\n{text}\n</user>"#);
        rest = rest
            .split_once(&envelope)
            .unwrap_or_else(|| panic!("missing or reordered {envelope} in {prompt}"))
            .1;
    }
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("live tree");
    let replay = tau_core::AgentTree::from_events(agent_id.clone(), &records);
    assert_eq!(
        crate::prompt::assemble_prompt_context_from(tree, tree.head()).context,
        crate::prompt::assemble_prompt_context_from(&replay, replay.head()).context,
    );
}

/// First-ready authorizes the turn without moving that occurrence behind later
/// input.
#[test]
fn queued_ui_cohort_preserves_fifo_after_end_turn() {
    for (delays, expected) in [
        (
            vec![Duration::ZERO, Duration::ZERO],
            vec![("P1", true, true), ("P2", true, true)],
        ),
        (
            vec![Duration::MAX, Duration::ZERO, Duration::MAX],
            vec![("P1", true, false), ("P2", true, true), ("P3", true, false)],
        ),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let id = durable_agent_id_for_conversation(&h, &cid);
        submit_ui(&mut h, &id, "first");
        let first = read_nth_prompt_created(&h, 0);
        for ((text, _, _), delay) in expected.iter().zip(delays) {
            submit_advised_ui(&mut h, &id, text, delay, Instant::now());
        }
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .len(),
            expected.len()
        );
        h.handle_provider_response_finished(provider_text_response(
            &first.agent_prompt_id,
            id.clone(),
            "visible answer",
        ))
        .expect("complete first response");
        assert_ui_cohort(&h, &id, &expected);
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .is_empty()
        );
    }
}

/// A flush preserves each input's response baseline on either side of a
/// response.
#[test]
fn queued_ui_cohort_flush_preserves_fifo_and_delay() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_ui(&mut h, &id, "first");
    let first = read_nth_prompt_created(&h, 0);
    submit_advised_ui(&mut h, &id, "P1", Duration::MAX, Instant::now());
    h.handle_provider_response_finished(provider_text_response(
        &first.agent_prompt_id,
        id.clone(),
        "visible answer",
    ))
    .expect("complete first response");
    submit_advised_ui(&mut h, &id, "P2", Duration::MAX, Instant::now());
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    submit_advised_ui(&mut h, &id, "", Duration::ZERO, Instant::now());
    assert_ui_cohort(&h, &id, &[("P1", true, true), ("P2", false, true)]);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
}

/// Authenticated UI transport establishes timing provenance independently of
/// the claimed originator.
#[test]
fn queued_ui_cohort_extension_originator_keeps_ui_delay_and_pull_only_admission() {
    for answer in ["visible answer", ""] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let id = durable_agent_id_for_conversation(&h, &cid);
        connect_test_client_with_origin(
            &mut h,
            "side-query-ui",
            tau_proto::ClientKind::Ui,
            ConnectionOrigin::Socket,
        );
        submit_ui(&mut h, &id, "first");
        let first = read_nth_prompt_created(&h, 0);
        let interactions =
            event_log_count(&h, |e| matches!(e, Event::AgentUserInteractionRecorded(_)));
        h.handle_client_ui_event_at(
            &crate::test_connection_id("side-query-ui"),
            Event::UiPromptSubmitted(UiPromptSubmitted {
                response_schema: None,
                delivery_delay: None,
                session_id: h.session_runtime.current_session_id.clone(),
                agent_id: id.clone(),
                text: "side query".into(),
                literal: true,
                message_class: tau_proto::PromptMessageClass::User,
                originator: tau_proto::PromptOriginator::Extension {
                    name: crate::test_extension_name("side-query"),
                    query_id: "side-query-id".into(),
                },
                ctx_id: None,
            }),
            Instant::now(),
        )
        .expect("attached UI submits query");
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentUserInteractionRecorded(_))),
            interactions
        );
        let pending = &h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts;
        assert_eq!(pending.len(), 1);
        assert!(!pending[0].creates_inference_activation());
        h.handle_provider_response_finished(provider_text_response(
            &first.agent_prompt_id,
            id.clone(),
            answer,
        ))
        .expect("complete first response");
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1
        );
        submit_advised_ui(&mut h, &id, "", Duration::ZERO, Instant::now());
        assert_ui_cohort(&h, &id, &[("side query", !answer.is_empty(), true)]);
    }
}

/// Capacity rejection of the first steer cannot expose the cohort's tail.
#[test]
fn queued_ui_cohort_retries_predecessor_before_submitting_tail() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_ui(&mut h, &id, "first");
    let first = read_nth_prompt_created(&h, 0);
    for text in ["P1", "P2"] {
        submit_advised_ui(&mut h, &id, text, Duration::ZERO, Instant::now());
    }
    connect_test_tool(&mut h, "queued-ui-capacity");
    h.handle_extension_event(
        "queued-ui-capacity",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept predecessor");
    h.handle_provider_response_finished(provider_text_response(
        &first.agent_prompt_id,
        id.clone(),
        "visible answer",
    ))
    .expect("finish first response");
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|p| &p.event),
        Some(Event::AgentPromptSteered(steer)) if steer.text == "P1"
    ));
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "queued-ui-capacity",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("reject approved steer at admission");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptSubmitted(p) if p.text == "P2")
        ),
        0
    );
    h.handle_publication_capacity_ready();
    assert_ui_cohort(&h, &id, &[("P1", true, true), ("P2", true, true)]);
}

fn submit_correlated_ui(
    h: &mut Harness,
    id: &tau_proto::AgentId,
    delay: Duration,
    schema: &serde_json::Value,
) {
    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: Some(Box::new(schema.clone())),
            delivery_delay: Some(tau_proto::UiPromptDelivery::Delay(delay)),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: id.clone(),
            text: "correlated".into(),
            literal: true,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("selected-ui-context".into()),
        },
    )
    .expect("queue correlated UI prompt");
}

#[test]
fn turn_floor_preserves_correlated_submission_across_tool_continuations() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let schema = serde_json::json!({"type": "integer"});
    let role = h.role_name_for_agent_id(&cid);
    h.config.available_roles.get_mut(&role).expect("role").tools = Some(Vec::new());
    h.config
        .accepted_harness_settings
        .agent_timing
        .min_turn_time = Duration::from_secs(1);
    submit_ui(&mut h, &id, "first");
    for index in 0..2 {
        let prompt = read_nth_prompt_created(&h, index);
        let route = h.provider_runtime.model_routes[&prompt.model].clone();
        h.process_provider_response_finished_report(
            &route,
            provider_tool_response(
                &prompt,
                &format!("fast-{index}"),
                "unregistered_delivery_tool",
                CborValue::Map(Vec::new()),
            ),
            None,
        );
        let deadline = h.next_turn_floor().expect("tool response floor");
        if index == 0 {
            submit_correlated_ui(&mut h, &id, Duration::ZERO, &schema);
            submit_ui(&mut h, &id, "trailing-input");
        }
        drive_turn_floor(&mut h, deadline);
        let continuation = read_nth_prompt_created(&h, index + 1);
        assert!(continuation.response_schema.is_none());
        let pending = &h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts;
        assert_eq!(
            pending.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(),
            ["correlated", "trailing-input"]
        );
    }
    h.config
        .accepted_harness_settings
        .agent_timing
        .min_turn_time = Duration::ZERO;
    let last = read_nth_prompt_created(&h, 2);
    h.handle_provider_response_finished(provider_text_response(
        &last.agent_prompt_id,
        id,
        "visible answer",
    ))
    .expect("finish");
    let next = read_nth_prompt_created(&h, 3);
    assert_eq!(next.ctx_id.as_deref(), Some("selected-ui-context"));
    assert_eq!(next.response_schema, Some(Box::new(schema)));
    let context = serde_json::to_string(&next.context).expect("context");
    assert!(
        context.find("correlated").expect("submission")
            < context.find("trailing-input").expect("suffix")
    );
}

/// A later ready input pulls both kinds of predecessor without changing
/// whether they can own a provider request.
#[test]
fn queued_ui_cohort_predecessor_keeps_its_activation_authority() {
    for (delay, activating) in [(Duration::MAX, false), (Duration::from_secs(3600), true)] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let role = h.role_name_for_agent_id(&cid);
        h.config.available_roles.get_mut(&role).expect("role").tools = Some(Vec::new());
        let id = durable_agent_id_for_conversation(&h, &cid);
        submit_ui(&mut h, &id, "first");
        let first = read_nth_prompt_created(&h, 0);
        let schema = serde_json::json!({"type": "integer"});
        submit_correlated_ui(&mut h, &id, delay, &schema);
        submit_advised_ui(&mut h, &id, "P2", Duration::ZERO, Instant::now());
        h.handle_provider_response_finished(provider_text_response(
            &first.agent_prompt_id,
            id.clone(),
            "visible answer",
        ))
        .expect("finish first response");
        assert_ui_cohort(
            &h,
            &id,
            &[("correlated", true, activating), ("P2", true, true)],
        );
        let next = read_nth_prompt_created(&h, 1);
        assert_eq!(
            next.ctx_id.as_deref(),
            activating.then_some("selected-ui-context")
        );
        assert_eq!(next.response_schema, activating.then_some(Box::new(schema)));
        assert!(event_log_events(&h).iter().any(|event| match event {
            Event::AgentPromptSteered(p) if !activating && p.text == "correlated" =>
                p.ctx_id.as_deref() == Some("selected-ui-context"),
            Event::AgentPromptSubmitted(p) if activating && p.text == "correlated" =>
                p.ctx_id.as_deref() == Some("selected-ui-context"),
            _ => false,
        }));
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .is_empty()
        );
    }
}

/// A correlated FIFO entry stays Submitted; compatible trailing context
/// joins its request without mutating which occurrence owns the schema.
#[test]
fn queued_ui_cohort_keeps_selected_response_schema() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let role = h.role_name_for_agent_id(&cid);
    h.config.available_roles.get_mut(&role).expect("role").tools = Some(Vec::new());
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_ui(&mut h, &id, "first");
    let first = read_nth_prompt_created(&h, 0);
    let schema = serde_json::json!({"type": "integer"});
    submit_advised_ui(&mut h, &id, "P1", Duration::MAX, Instant::now());
    submit_correlated_ui(&mut h, &id, Duration::ZERO, &schema);
    submit_advised_ui(&mut h, &id, "P3", Duration::ZERO, Instant::now());
    connect_test_tool(&mut h, "queued-ui-correlation");
    h.handle_extension_event(
        "queued-ui-correlation",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept selected submission");
    h.handle_provider_response_finished(provider_text_response(
        &first.agent_prompt_id,
        id.clone(),
        "visible answer",
    ))
    .expect("finish first response");
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|p| &p.event),
        Some(Event::AgentPromptSubmitted(p)) if p.text == "correlated"
    ));
    assert_eq!(
        event_log_count(&h, |e| matches!(
            e, Event::AgentPromptSteered(p) if p.text == "P3"
        )),
        0
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );

    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .front()
            .map(|prompt| prompt.text.as_str()),
        Some("P3"),
        "ready suffix must stay queued while P2 owns the publication cut",
    );
    h.handle_extension_event(
        "queued-ui-correlation",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit selected input before steering the suffix");
    assert_ui_cohort(
        &h,
        &id,
        &[
            ("P1", true, false),
            ("correlated", true, true),
            ("P3", true, true),
        ],
    );
    let next = read_nth_prompt_created(&h, 1);
    assert_eq!(next.ctx_id.as_deref(), Some("selected-ui-context"));
    assert_eq!(next.response_schema, Some(Box::new(schema)));
}

/// Install one user-invocable fixture skill on a directed owner route.
fn install_queued_skill_owner(h: &mut Harness, root: &Path) -> tau_proto::ConnectionId {
    let source = crate::test_connection_id("queued-skill-owner");
    connect_ready_configured_extension(h, source.as_str(), "packaged", tau_proto::ClientKind::Tool);
    let path = root.join("guide.md");
    std::fs::write(
        &path,
        "---\ndescription: A guide\n---\nbody from the skill owner",
    )
    .expect("write skill fixture");
    h.apply_fixture_session(
        &source,
        tau_proto::ExtensionSessionDiscoverySnapshotDeclared {
            catalog: None,
            frontmatter_diagnostics: Vec::new(),
            session_id: h.session_runtime.current_session_id.clone(),
            agents_files: Vec::new(),
            skills: vec![tau_proto::DiscoverySkillCandidate {
                scope: tau_proto::DiscoveryScope::Other,
                visibility: Default::default(),
                name: "guide".into(),
                description: "A guide".into(),
                file_path: path,
                add_to_prompt: false,
                user_invocable: true,
                disable_model_invocation: false,
                argument_hint: None,
                sampled_modified: None,
            }],
        },
    );
    source
}

/// An eligible skill before a separate response owner still joins the current
/// cut. Provider dispatch waits for the read, while the response owner remains
/// queued for a later cut.
#[test]
fn queued_ui_cohort_reads_skill_before_next_response_boundary() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    install_queued_skill_owner(&mut h, td.path());
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    assert!(h.user_skill_address(&id, ":skill guide").is_some());
    submit_ui(&mut h, &id, "first");
    let first = read_nth_prompt_created(&h, 0);
    submit_advised_ui(&mut h, &id, "ready input", Duration::ZERO, Instant::now());
    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: Some(tau_proto::UiPromptDelivery::Delay(Duration::MAX)),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: id.clone(),
            text: ":skill guide".into(),
            literal: false,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("queue pull-only skill");
    submit_correlated_ui(
        &mut h,
        &id,
        Duration::from_secs(3600),
        &serde_json::json!({"type": "integer"}),
    );

    h.handle_provider_response_finished(provider_text_response(
        &first.agent_prompt_id,
        id.clone(),
        "visible answer",
    ))
    .expect("finish first response");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    skill_fixture::serve(&mut h);

    let next = read_nth_prompt_created(&h, 1);
    assert_eq!(next.ctx_id, None);
    let input = next.context.flatten();
    let context: Vec<_> = input.iter().filter_map(text_part).collect();
    let ready = context
        .iter()
        .position(|text| text.contains("\nready input\n"))
        .expect("the activation input");
    let skill = context
        .iter()
        .position(|text| text.contains("body from the skill owner"))
        .expect("expanded skill belongs to the same request");
    assert!(ready < skill);
    let pending = &h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].ctx_id.as_deref(), Some("selected-ui-context"));
}

/// A disconnected frozen owner cannot dispatch skill commands or strand the
/// ordinary input behind them, either in the dispatch loop or a deferred fold.
#[test]
fn disconnected_skill_owner_drains_queued_backlog() {
    const BACKLOG: usize = 96;
    for deferred_fold in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let owner = install_queued_skill_owner(&mut h, td.path());
        let cid = ensure_test_user_agent(&mut h);
        let id = durable_agent_id_for_conversation(&h, &cid);
        submit_ui(&mut h, &id, "first");
        let first = read_nth_prompt_created(&h, 0);
        submit_advised_ui(
            &mut h,
            &id,
            "earlier passive input",
            Duration::MAX,
            Instant::now(),
        );
        for index in 0..BACKLOG {
            h.handle_authenticated_ui_prompt_submitted(
                crate::harness::harness_connection_id(),
                UiPromptSubmitted {
                    response_schema: None,
                    delivery_delay: None,
                    session_id: h.session_runtime.current_session_id.clone(),
                    agent_id: id.clone(),
                    text: format!(":skill guide {index}"),
                    literal: false,
                    message_class: tau_proto::PromptMessageClass::User,
                    originator: tau_proto::PromptOriginator::User,
                    ctx_id: None,
                },
            )
            .expect("queue skill command");
        }
        submit_ui(&mut h, &id, "trailing ordinary input");

        let terminal = if deferred_fold {
            // Even an unregistered tool yields a result and an owned
            // post-tool continuation that must wait for the fold.
            provider_tool_response(
                &first,
                "fold-tool",
                "unregistered_delivery_tool",
                CborValue::Map(Vec::new()),
            )
        } else {
            provider_text_response(&first.agent_prompt_id, id.clone(), "visible answer")
        };
        h.handle_provider_response_finished(terminal)
            .expect("finish first inference");
        let dispatch = &h.agent_runtime.agent_registry.agents[&cid].dispatch;
        assert_eq!(dispatch.discovery_fold_pending, deferred_fold);
        assert!(dispatch.pending_prompts[1].skill_read_reservation.is_some());
        let created =
            |h: &Harness| event_log_count(h, |e| matches!(e, Event::AgentPromptCreated(_)));
        assert_eq!(created(&h), 1);

        h.handle_disconnect(&owner);
        assert_eq!(
            created(&h),
            2,
            "disconnect itself resumes inference (deferred fold: {deferred_fold})"
        );
        // A late reply to the first read must not revive the rejected slot.
        assert!(skill_fixture::serve_one(&mut h));
        assert!(!skill_fixture::serve_one(&mut h));
        let dispatch = &h.agent_runtime.agent_registry.agents[&cid].dispatch;
        assert!(!dispatch.discovery_fold_pending);
        assert!(dispatch.pending_prompts.is_empty());
        let events = event_log_events(&h);
        let rejected: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::AgentPromptRejected(rejected) if rejected.agent_id == id => Some(rejected),
                _ => None,
            })
            .collect();
        assert_eq!(rejected.len(), BACKLOG);
        assert!(rejected.iter().all(|row| row.class_index == Some(1)));
        assert!(
            rejected[0]
                .message
                .ends_with("skill owner unavailable or timed out")
        );
        assert!(
            rejected[1..]
                .iter()
                .all(|row| row.message.ends_with("skill owner is unavailable"))
        );
        let admitted: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::AgentPromptSubmitted(row) if row.agent_id == id => Some(row.text.as_str()),
                Event::AgentPromptSteered(row) if row.agent_id == id => Some(row.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            admitted,
            ["first", "earlier passive input", "trailing ordinary input"]
        );

        h.try_advance_queue();
        assert_eq!(
            created(&h),
            2,
            "the next inference runs exactly once (deferred fold: {deferred_fold})"
        );
        let next = read_nth_prompt_created(&h, 1);
        let context = serde_json::to_string(&next.context).expect("serialize context");
        assert_eq!(context.matches("trailing ordinary input").count(), 1);
    }
}

/// A fresh wake on an idle agent must respect the same response boundaries
/// as work queued behind a running prompt.
#[test]
fn fresh_wake_preserves_finite_ui_response_owner() {
    for timer in [false, true] {
        for (delay, activating) in [(Duration::MAX, false), (Duration::from_secs(3600), true)] {
            let td = TempDir::new().expect("tempdir");
            let mut h = quiet_provider_harness(td.path()).expect("harness");
            let cid = ensure_test_user_agent(&mut h);
            // Response hints apply only to tool-free requests.
            let role = h.role_name_for_agent_id(&cid);
            h.config.available_roles.get_mut(&role).expect("role").tools = Some(Vec::new());
            let id = durable_agent_id_for_conversation(&h, &cid);
            connect_ready_configured_extension(
                &mut h,
                "utils-ext",
                "utils-ext",
                tau_proto::ClientKind::Tool,
            );
            let schema = serde_json::json!({"type":"integer"});
            submit_correlated_ui(&mut h, &id, delay, &schema);
            let created =
                |h: &Harness| event_log_count(h, |e| matches!(e, Event::AgentPromptCreated(_)));
            assert_eq!(created(&h), 0);
            if timer {
                h.handle_extension_event(
                    "utils-ext",
                    TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
                        tau_proto::ExtInternalPromptSubmitRequest {
                            delivery_delay: Some(Duration::ZERO),
                            agent_id: id.clone(),
                            content: tau_proto::InternalPromptContent::Notice(
                                tau_proto::ContextNotice::builder("wake-marker"),
                            ),
                            ctx_id: Some("timer:wake:1".into()),
                            activation_kind: Some(tau_proto::InternalPromptActivationKind::Timer),
                        },
                    )),
                )
                .expect("fire timer");
            } else {
                submit_advised_ui(&mut h, &id, "wake-marker", Duration::ZERO, Instant::now());
            }
            assert_eq!(created(&h), 1);
            let next = read_nth_prompt_created(&h, 0);
            let body = serde_json::to_string(&next.context).expect("serialize");
            for marker in ["correlated", "wake-marker"] {
                assert_eq!(body.matches(marker).count(), 1);
            }
            let owner = if activating {
                Some("selected-ui-context")
            } else {
                timer.then_some("timer:wake:1")
            };
            assert_eq!(next.ctx_id.as_deref(), owner);
            assert_eq!(next.response_schema, activating.then_some(Box::new(schema)));
            if activating && timer {
                assert!(event_log_events(&h).iter().any(|event| matches!(event,
                    Event::AgentPromptSteered(p) if p.ctx_id.as_deref() == Some("timer:wake:1")
                )));
            }
            h.handle_provider_response_finished(provider_text_response(
                &next.agent_prompt_id,
                id.clone(),
                "42",
            ))
            .expect("finish response");
            h.process_notification_delivery_deadlines_at(
                Instant::now() + Duration::from_secs(7200),
            );
            h.try_advance_queue();
            assert_eq!(created(&h), 1);
        }
    }
}
