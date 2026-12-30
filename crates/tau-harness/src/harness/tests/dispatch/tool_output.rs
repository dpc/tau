//! Ordered output policy, publication custody, and recovery.

use std::time::{Duration, Instant};

use tau_proto::ToolResultKind;

use super::*;
use crate::agent::PendingMessageWakeSource;

/// Accepted partials are immediately durable but only trigger at the oldest
/// ten-second deadline. Later frames and duplicate reports must not debounce
/// the wake, and one due turn must opportunistically include both frames.
#[test]
fn partial_delivery_batches_without_debouncing_or_duplicate_activation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let connection = crate::test_connection_id("stream-worker");
    connect_ready_configured_extension(
        &mut h,
        "stream-worker",
        "stream-worker",
        tau_proto::ClientKind::Tool,
    );
    let mut spec = instant_background_test_tool_spec("streaming");
    spec.tags
        .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
    h.tool_routing.registry.register(&connection, spec.clone());
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    h.prompt_coordination
        .prompt_runtime
        .tool_specs
        .insert(test_agent_prompt_id("sp-batched-stream"), vec![spec]);
    start_background_tool_and_finish_placeholder_turn(&mut h, &cid, "batched-stream", "streaming");
    let prompt_count = |h: &Harness| {
        event_log_events(h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count()
    };
    let before = prompt_count(&h);
    let received_before = Instant::now();
    let first = Event::ToolOutputReported(tau_proto::ToolOutputReport {
        call_id: "batched-stream".into(),
        tool_name: ToolName::new("streaming"),
        sequence: 0,
        text: "first accepted frame".into(),
        omitted_bytes: 0,
    });
    h.handle_extension_event_inner(&connection, first.clone())
        .expect("first frame");
    let received_after = Instant::now();
    let deadline = h.next_notification_delivery_deadline().expect("deadline");
    assert!(deadline >= received_before + Duration::from_secs(10));
    assert!(deadline <= received_after + Duration::from_secs(10));
    h.handle_extension_event_inner(&connection, first)
        .expect("duplicate frame");
    h.handle_extension_event_inner(
        &connection,
        Event::ToolOutputReported(tau_proto::ToolOutputReport {
            call_id: "batched-stream".into(),
            tool_name: ToolName::new("streaming"),
            sequence: 1,
            text: "second accepted frame".into(),
            omitted_bytes: 0,
        }),
    )
    .expect("second frame");
    assert_eq!(h.next_notification_delivery_deadline(), Some(deadline));
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("already durable");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::ToolOutputUpdated(_)))
            .count(),
        2
    );
    h.process_notification_delivery_deadlines_at(deadline - Duration::from_nanos(1));
    assert_eq!(prompt_count(&h), before);
    h.process_notification_delivery_deadlines_at(deadline);
    assert_eq!(prompt_count(&h), before + 1);
    h.process_notification_delivery_deadlines_at(deadline + Duration::from_secs(30));
    assert_eq!(prompt_count(&h), before + 1);
    let text = materialized_source_text(
        h.session_runtime
            .agent_store
            .agent(agent.as_str())
            .expect("tree"),
    );
    assert_eq!(text.matches("first accepted frame").count(), 1);
    assert_eq!(text.matches("second accepted frame").count(), 1);
    let active = active_prompt_for(&h, &cid);
    h.handle_provider_response_finished(provider_text_response(
        &active,
        agent.clone(),
        "updates acknowledged",
    ))
    .expect("finish update turn");
    h.handle_extension_event_inner(
        &connection,
        Event::ToolResultReported(final_tool_result(
            "batched-stream",
            "streaming",
            "final frame",
        )),
    )
    .expect("complete background call");
    h.process_notification_delivery_deadlines_at(
        h.next_notification_delivery_deadline()
            .expect("terminal wake"),
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let cold = tau_core::AgentTree::try_from_events(agent.clone(), &records).expect("cold replay");
    for tree in [
        h.session_runtime
            .agent_store
            .agent(agent.as_str())
            .expect("live"),
        &cold,
    ] {
        let assembled = crate::prompt::assemble_prompt_context_from(tree, tree.head()).context;
        assert_background_codex_outputs(&assembled);
    }
    h.shutdown().expect("shutdown");
}

/// Count included batches, including those pulled forward by another call's
/// wake. Neither the producer's frame count nor another invocation sets
/// cadence.
#[test]
fn shell_output_deadlines_back_off_per_delivered_batch() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let connection = crate::test_connection_id("stream-worker");
    connect_ready_configured_extension(
        &mut h,
        "stream-worker",
        "stream-worker",
        tau_proto::ClientKind::Tool,
    );
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let specs = ["exec", "stream"]
        .into_iter()
        .map(|tool| {
            let mut spec = instant_background_test_tool_spec(tool);
            spec.tags
                .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
            if tool == "exec" {
                spec.tags.push(tau_proto::ToolTag::new("shell:exec"));
            }
            spec
        })
        .collect();
    declare_stream_round(
        &mut h,
        &cid,
        specs,
        vec![("long", "exec"), ("new", "exec"), ("other", "stream")],
    );
    let placeholder = active_prompt_for(&h, &cid);
    h.handle_provider_response_finished(provider_text_response(
        &placeholder,
        agent.clone(),
        "placeholders acknowledged",
    ))
    .expect("finish placeholder turn");
    let report = |h: &mut Harness, id: &str, sequence| {
        h.handle_extension_event_inner(
            &connection,
            Event::ToolOutputReported(tau_proto::ToolOutputReport {
                call_id: id.into(),
                tool_name: ToolName::new(if id == "other" { "stream" } else { "exec" }),
                sequence,
                text: format!("{id} frame {sequence}"),
                omitted_bytes: 0,
            }),
        )
        .expect("report");
    };
    let deadline_after = |h: &Harness, before, seconds| {
        let deadline = h
            .next_notification_delivery_deadline()
            .expect("scheduled wake");
        let delay = Duration::from_secs(seconds);
        assert!(
            deadline >= before + delay && deadline <= Instant::now() + delay,
            "expected {seconds}s"
        );
        deadline
    };
    let deliver = |h: &mut Harness, deadline| {
        h.process_notification_delivery_deadlines_at(deadline);
        let active = active_prompt_for(h, &cid);
        h.handle_provider_response_finished(provider_text_response(
            &active,
            agent.clone(),
            "updates acknowledged",
        ))
        .expect("finish update turn");
    };
    for (sequence, secs) in [10, 20, 40, 80, 160, 300, 300].into_iter().enumerate() {
        let before = Instant::now();
        report(&mut h, "long", 2 * sequence as u64);
        let deadline = deadline_after(&h, before, secs);
        report(&mut h, "long", 2 * sequence as u64 + 1);
        assert_eq!(h.next_notification_delivery_deadline(), Some(deadline));
        if sequence == 1 {
            let before = Instant::now();
            report(&mut h, "new", 0);
            let earlier = deadline_after(&h, before, 10);
            deliver(&mut h, earlier);
        } else {
            deliver(&mut h, deadline);
        }
    }
    for sequence in 0..2 {
        let before = Instant::now();
        report(&mut h, "other", sequence);
        let deadline = deadline_after(&h, before, 10);
        deliver(&mut h, deadline);
    }
    report(&mut h, "long", 14);
    let before = Instant::now();
    h.handle_extension_event_inner(
        &connection,
        Event::ToolResultReported(final_tool_result("long", "exec", "done")),
    )
    .expect("terminal");
    let deadline = deadline_after(&h, before, 5);
    deliver(&mut h, deadline);
    h.shutdown().expect("shutdown");
}

/// The placeholder closes the real call. Later observations of that same call
/// keep its ID in the envelope, not in a second linked result.
fn assert_background_codex_outputs(context: &tau_proto::PromptContext) {
    let wire = tau_provider_codex::test_context_input(context);
    let outputs: Vec<_> = wire
        .as_array()
        .expect("input")
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .collect();
    let [placeholder, first, second, terminal] = outputs.as_slice() else {
        panic!("expected one placeholder, two updates, and one terminal: {wire}");
    };
    assert_eq!(placeholder["call_id"], "batched-stream");
    assert!(
        placeholder["output"]
            .as_str()
            .expect("placeholder")
            .contains("running-in-background")
    );
    for (item, terminal, payload) in [
        (first, false, "first accepted frame"),
        (second, false, "second accepted frame"),
        (terminal, true, "final frame"),
    ] {
        let text = item["output"][0]["text"].as_str().expect("output text");
        assert!(
            text.contains(&format!(
                "call_id=\"batched-stream\" terminal=\"{terminal}\""
            )),
            "{text}"
        );
        assert!(text.contains(payload), "{text}");
        assert_eq!(item["name"], "tool_data");
        assert!(item.get("call_id").is_none());
        assert_eq!(wire.to_string().matches(payload).count(), 1);
    }
}

/// A streamed terminal must capture before pruning. Folding the same terminal
/// without a capture must yield identical source on replay.
#[test]
fn background_error_capture_matches_uncaptured_replay() {
    use tau_proto::ToolBackgroundErrorOutcome::{Cancelled, Error};
    for (outcome, message, details, expected) in [
        (
            Cancelled,
            " ",
            Some(CborValue::Null),
            "reason: final capture unavailable",
        ),
        (
            Cancelled,
            "missing",
            Some(CborValue::Text(String::new())),
            "",
        ),
        (
            Cancelled,
            "ignored",
            Some(CborValue::Text("final tail".into())),
            "final tail",
        ),
        (
            Error,
            "Tool call canceled",
            None,
            "error: Tool call canceled",
        ),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let connection = crate::test_connection_id("stream-worker");
        connect_ready_configured_extension(
            &mut h,
            "stream-worker",
            "stream-worker",
            tau_proto::ClientKind::Tool,
        );
        let mut spec = instant_background_test_tool_spec("streaming");
        spec.tags
            .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
        h.tool_routing.registry.register(&connection, spec.clone());
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        h.prompt_coordination
            .prompt_runtime
            .tool_specs
            .insert(test_agent_prompt_id("sp-error-stream"), vec![spec]);
        start_background_tool_and_finish_placeholder_turn(
            &mut h,
            &cid,
            "error-stream",
            "streaming",
        );
        h.handle_background_tool_error_with_outcome(
            Some(crate::harness::harness_connection_id()),
            tau_proto::ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id: "error-stream".into(),
                tool_name: ToolName::new("streaming"),
                tool_type: tau_proto::ToolType::Function,
                message: message.into(),
                details: details.clone(),
                display: None,
                originator: tau_proto::PromptOriginator::User,
            },
            BackgroundCompletionPromptMode::QueuePassive,
            tau_proto::ToolTerminalCause::LifecycleTeardown,
            outcome,
        );
        let mut records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records")
            .to_vec();
        let error = records
            .iter_mut()
            .find_map(|record| match &mut record.event {
                Event::ToolBackgroundError(error) => Some(error),
                _ => None,
            })
            .expect("background terminal");
        assert_eq!(error.details, None);
        let capture = error.captured_output.take().expect("streamed capture");
        assert_eq!(capture.outcome, Some(outcome.into()));
        assert_eq!(capture.text, expected);
        error.details = details;
        let cold = tau_core::AgentTree::try_from_events(agent.clone(), &records)
            .expect("uncaptured replay");
        let live = h
            .session_runtime
            .agent_store
            .agent(agent.as_str())
            .expect("live");
        let source = materialized_source_text(live);
        assert_eq!(source.contains("status: canceled"), outcome == Cancelled);
        if expected.is_empty() {
            assert!(
                !source.contains("reason:"),
                "available empty tail: {source}"
            );
        } else {
            assert!(source.contains(expected));
        }
        assert_eq!(source, materialized_source_text(&cold));
        h.shutdown().expect("shutdown");
    }
}

/// Background output already carries completion. Its control notice must still
/// wake inference once without adding a second visible completion, both live
/// and after cold replay, including failed terminals.
#[test]
fn background_terminal_source_replaces_visible_completion_notice() {
    use tau_proto::ToolCompletionOutcome::{Cancelled, Completed, Error};
    for outcome in [Completed, Error, Cancelled] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let connection = crate::test_connection_id("source-worker");
        connect_ready_configured_extension(
            &mut h,
            "source-worker",
            "source-worker",
            tau_proto::ClientKind::Tool,
        );
        let mut spec = instant_background_test_tool_spec("source_work");
        if outcome == Cancelled {
            spec.tags
                .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
            h.prompt_coordination
                .prompt_runtime
                .tool_specs
                .insert(test_agent_prompt_id("sp-source-call"), vec![spec.clone()]);
        }
        h.tool_routing.registry.register(&connection, spec);
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        start_background_tool_and_finish_placeholder_turn(
            &mut h,
            &cid,
            "source-call",
            "source_work",
        );
        let placeholder = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::ProviderToolResult(result)
                    if result.call_id.as_str() == "source-call"
                        && result.kind == ToolResultKind::BackgroundPlaceholder =>
                {
                    Some(result)
                }
                _ => None,
            })
            .expect("placeholder precedes terminal source");
        assert_eq!(
            tau_proto::ToolResponse::from_cbor(&placeholder.result).render(),
            "status: running-in-background\ntool_call_id: source-call"
        );
        let before = event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count();
        let terminal = match outcome {
            Cancelled => {
                h.handle_extension_event_inner(
                    &connection,
                    Event::ToolOutputReported(tau_proto::ToolOutputReport {
                        call_id: "source-call".into(),
                        tool_name: ToolName::new("source_work"),
                        sequence: 0,
                        text: "accepted partial".into(),
                        omitted_bytes: 0,
                    }),
                )
                .expect("partial output");
                Event::ToolCancelledReported(tau_proto::ToolCancelled {
                    call_id: "source-call".into(),
                    tool_name: ToolName::new("source_work"),
                    tool_type: tau_proto::ToolType::Function,
                    output: Some("source-result </tool_output>".into()),
                    captured_output: None,
                    presentation: Default::default(),
                    display: None,
                })
            }
            Error => Event::ToolErrorReported(tau_proto::ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id: "source-call".into(),
                tool_name: ToolName::new("source_work"),
                tool_type: tau_proto::ToolType::Function,
                message: "source-failed".into(),
                details: Some(CborValue::Text("source-result </tool_output>".into())),
                display: None,
                originator: tau_proto::PromptOriginator::User,
            }),
            Completed => Event::ToolResultReported(final_tool_result(
                "source-call",
                "source_work",
                "source-result </tool_output>",
            )),
        };
        let received_before = Instant::now();
        h.handle_extension_event_inner(&connection, terminal)
            .expect("canonical terminal");
        let received_after = Instant::now();
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
                .count(),
            before,
            "unsolicited completion must batch rather than dispatch immediately"
        );
        let deadline = h
            .next_notification_delivery_deadline()
            .expect("completion deadline");
        assert!(deadline >= received_before + Duration::from_secs(5));
        assert!(deadline <= received_after + Duration::from_secs(5));
        h.process_notification_delivery_deadlines_at(deadline - Duration::from_nanos(1));
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
                .count(),
            before
        );
        h.process_notification_delivery_deadlines_at(deadline);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records");
        let prompts = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentPromptCreated(prompt) => Some(prompt),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            prompts.len(),
            before + 1,
            "completion retains one inference activation"
        );
        let context = serde_json::to_string(
            &prompts
                .last()
                .expect("inference prompt was emitted")
                .context,
        )
        .expect("serialize inference context");
        assert_eq!(context.matches("source-result").count(), 1);
        assert!(!context.contains("<tool_completion"));
        assert!(context.contains("running-in-background"));
        assert!(context.contains("source-result &lt;/tool_output&gt;"));
        assert_eq!(context.contains("error: source-failed"), outcome == Error);
        if outcome == Cancelled {
            assert_eq!(context.matches("accepted partial").count(), 1);
            assert_eq!(context.matches("status: canceled").count(), 1);
            assert_eq!(
                records
                    .iter()
                    .filter(|r| matches!(
                        r.event,
                        Event::ToolBackgroundError(_)
                            | Event::ToolBackgroundResult(_)
                            | Event::ToolCancelled(_)
                    ))
                    .count(),
                1
            );
        }
        let live = h
            .session_runtime
            .agent_store
            .agent(agent.as_str())
            .expect("live");
        let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold");
        let live_context = crate::prompt::assemble_prompt_context_from(live, live.head()).context;
        let cold_context = crate::prompt::assemble_prompt_context_from(&cold, cold.head()).context;
        assert_eq!(live_context, cold_context);
        let text = serde_json::to_string(&cold_context).expect("serialize replayed context");
        assert_eq!(text.matches("source-result").count(), 1);
        assert!(!text.contains("<tool_completion"));
        assert!(records.iter().any(|record| matches!(&record.event,
            Event::AgentPromptSubmitted(prompt) if prompt.internal_kind == Some(tau_proto::InternalPromptKind::BackgroundToolCompletion)
        )), "durable control delivery must remain");
        h.shutdown().expect("shutdown");
    }
}

/// Startup repairs the unresolved sibling without resurrecting absorbed source
/// wakes or delivering the native source again on a subsequent resume.
#[test]
fn native_output_recovery_with_unresolved_sibling_dispatches_once() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let connection = crate::test_connection_id("stream-worker");
    connect_ready_configured_extension(
        &mut h,
        "stream-worker",
        "stream-worker",
        tau_proto::ClientKind::Tool,
    );
    let mut stream = scheduled_test_tool_spec(
        "streaming",
        tau_proto::BackgroundSupport::MinForegroundSeconds(60),
    );
    stream
        .tags
        .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
    h.tool_routing.registry.register(&connection, stream);
    h.tool_routing.registry.register(
        &connection,
        scheduled_test_tool_spec("blocking", tau_proto::BackgroundSupport::Never),
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("run both tools".into()))
        .expect("dispatch");
    let source = read_nth_prompt_created(&h, 0);
    let mut response = provider_tool_response(
        &source,
        "stream-call",
        "streaming",
        CborValue::Map(Vec::new()),
    );
    response
        .output_items
        .push(ContextItem::ToolCall(ToolCallItem {
            call_id: "block-call".into(),
            name: ToolName::new("blocking"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(Vec::new()),
            raw_arguments_json: None,
            responses_envelope: None,
        }));
    h.handle_provider_response_finished(response)
        .expect("declare tool round");
    for (sequence, text) in ["native-recovery-first", "native-recovery-second"]
        .into_iter()
        .enumerate()
    {
        h.handle_extension_event_inner(
            &connection,
            Event::ToolOutputReported(tau_proto::ToolOutputReport {
                call_id: "stream-call".into(),
                tool_name: ToolName::new("streaming"),
                sequence: sequence as u64,
                text: text.into(),
                omitted_bytes: 0,
            }),
        )
        .expect("accepted output");
    }
    h.handle_extension_event_inner(
        &connection,
        Event::ToolResultReported(final_tool_result(
            "stream-call",
            "streaming",
            "native-recovery-tail",
        )),
    )
    .expect("native terminal");
    assert!(materialized_source_text(default_agent_tree(&h)).is_empty());
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("crash prefix");
    h.shutdown().expect("shutdown");
    wait_for_session_unlock(&state, "s1");
    rewrite_agent_records(&state, &agent, &records);
    let mut restored =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("restore");
    let events = event_log_events(&restored);
    let prompts = events
        .iter()
        .filter_map(|event| match event {
            Event::AgentPromptCreated(prompt) => Some(prompt),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        prompts.len(),
        1,
        "sibling repair must dispatch exactly once"
    );
    let context = serde_json::to_string(&prompts[0].context).expect("context");
    for text in [
        "native-recovery-first",
        "native-recovery-second",
        "native-recovery-tail",
    ] {
        assert_eq!(context.matches(text).count(), 1);
    }
    assert!(
        restored
            .derive_replay_message_wakes(agent.as_str())
            .is_empty()
    );
    let cid = test_user_agent(&restored);
    assert!(
        !restored.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .iter()
            .any(|wake| matches!(wake.source, PendingMessageWakeSource::ToolOutput { .. }))
    );
    restored
        .handle_provider_response_finished(provider_text_response(
            &prompts[0].agent_prompt_id,
            agent,
            "recovered",
        ))
        .expect("close recovery");
    restored.shutdown().expect("shutdown restored");
    wait_for_session_unlock(&state, "s1");
    let mut again =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("second restore");
    assert!(
        !event_log_events(&again)
            .iter()
            .any(|event| matches!(event, Event::AgentPromptCreated(_)))
    );
    again.shutdown().expect("second shutdown");
}

/// Incremental source is ordinary activating input: it never interrupts a live
/// provider, but contributes ordinary queued-input recovery authority. Final
/// source alone is passive; independent ordinary interrupted-inference retry
/// still applies to the uncertain owner in both cases.
#[test]
fn output_recovery_preserves_live_inference_and_final_activation_boundary() {
    for incremental in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let mut h = quiet_provider_harness(&state).expect("start");
        let connection = crate::test_connection_id("stream-worker");
        connect_ready_configured_extension(
            &mut h,
            "stream-worker",
            "stream-worker",
            tau_proto::ClientKind::Tool,
        );
        let mut spec = instant_background_test_tool_spec("streaming");
        spec.tags
            .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
        h.tool_routing.registry.register(&connection, spec.clone());
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        h.prompt_coordination
            .prompt_runtime
            .tool_specs
            .insert(test_agent_prompt_id("sp-recovery-stream"), vec![spec]);
        start_background_tool_and_finish_placeholder_turn(
            &mut h,
            &cid,
            "recovery-stream",
            "streaming",
        );
        // Hold the marked dispatch before AgentPromptStarted, the uncertain
        // restart cut. Live runtime still owns an active inference.
        let owner = test_agent_prompt_id("stream-active-owner");
        seed_agent_thinking(&mut h, &cid, owner.as_str());
        h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .dispatch
            .in_flight_prompt = Some(owner.clone());
        h.prompt_coordination
            .prompt_runtime
            .agents
            .insert(owner.clone(), cid.clone());
        let through = h
            .session_runtime
            .agent_store
            .agent(agent.as_str())
            .expect("tree")
            .head()
            .expect("head");
        h.session_runtime
            .agent_store
            .append_agent_event_at(
                agent.as_str(),
                None,
                tau_core::AgentEventParent::InheritHead,
                Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                    output_length_continuation: None,
                    agent_id: agent.clone(),
                    transaction_id: None,
                    agent_prompt_id: owner.clone(),
                    through: tau_proto::AgentHead::Node(through),
                    model: "test/model".into(),
                    operation: tau_proto::PromptOperation::Inference,
                    activation_cut: tau_proto::AgentHead::Root,
                }),
                tau_proto::UnixMicros::now(),
            )
            .expect("seed durable dispatch cut without starting its provider");
        let before = event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count();
        if incremental {
            h.handle_extension_event_inner(
                &connection,
                Event::ToolOutputReported(tau_proto::ToolOutputReport {
                    call_id: "recovery-stream".into(),
                    tool_name: ToolName::new("streaming"),
                    sequence: 0,
                    text: "incremental-recovery-sentinel".to_owned(),
                    omitted_bytes: 0,
                }),
            )
            .expect("live incremental input");
        }
        // Capture the legitimate canonical-terminal/before-notice crash cut.
        // The final source has no independent activation authority.
        h.publish_for_agent(
            &cid,
            Event::ToolBackgroundResult(tau_proto::ToolBackgroundResult {
                provider_content: Vec::new(),
                captured_output: None,
                call_id: "recovery-stream".into(),
                tool_name: ToolName::new("streaming"),
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Text("final-recovery-sentinel".to_owned()),
                originator: tau_proto::PromptOriginator::User,
                display: None,
            }),
        );
        assert_eq!(
            active_prompt_for(&h, &cid),
            owner,
            "never interrupt live inference"
        );
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
                .count(),
            before
        );
        assert_eq!(
            h.session_runtime
                .agent_store
                .agent(agent.as_str())
                .expect("tree")
                .marked_inference_has_deferred_prompt_activation(&owner),
            incremental
        );
        let queued_wakes = &h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes;
        assert_eq!(
            queued_wakes
                .iter()
                .filter(|wake| matches!(
                    wake.source,
                    crate::agent::PendingMessageWakeSource::ToolOutput {
                        terminal: false,
                        ..
                    }
                ))
                .count(),
            usize::from(incremental)
        );
        assert!(
            !queued_wakes.iter().any(|wake| matches!(
                wake.source,
                crate::agent::PendingMessageWakeSource::ToolOutput { terminal: true, .. }
            )),
            "final source must not synthesize activation"
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("crash prefix");
        assert!(
            records.iter().any(|record| matches!(&record.event,
                Event::AgentInferenceDispatchStarted(mark) if mark.agent_prompt_id == owner
            )),
            "marked owner missing: {:?}",
            records
                .iter()
                .map(|record| record.event.name())
                .collect::<Vec<_>>()
        );
        h.shutdown().expect("release live store");
        wait_for_session_unlock(&state, "s1");
        rewrite_agent_records(&state, &agent, &records);
        let mut restored =
            quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
                .expect("cold restore");
        let events = event_log_events(&restored);
        let successors = events
            .iter()
            .filter_map(|event| match event {
                Event::AgentPromptCreated(prompt) => Some(prompt),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            successors.len(),
            1,
            "ordinary interrupted recovery dispatches once"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event,
                    Event::ProviderResponseFinished(response) if response.agent_prompt_id == owner
                        && response.interrupted_retry
                ))
                .count(),
            1
        );
        let context = serde_json::to_string(&successors[0].context).expect("context");
        assert_eq!(context.matches("final-recovery-sentinel").count(), 1);
        if incremental {
            assert_eq!(context.matches("incremental-recovery-sentinel").count(), 1);
            assert!(
                context.find("incremental-recovery-sentinel")
                    < context.find("final-recovery-sentinel")
            );
        }
        let cid = test_user_agent(&restored);
        restored
            .handle_provider_response_finished(provider_text_response(
                &successors[0].agent_prompt_id,
                agent.clone(),
                "recovered",
            ))
            .expect("close recovered owner");
        assert!(matches!(
            restored.agent_runtime.agent_registry.agents[&cid]
                .turn
                .turn_state,
            AgentTurnState::Idle
        ));
        restored.shutdown().expect("shutdown restored");
        wait_for_session_unlock(&state, "s1");
        let mut again =
            quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
                .expect("second restore");
        assert!(
            !event_log_events(&again)
                .iter()
                .any(|event| matches!(event, Event::AgentPromptCreated(_))),
            "accepted occurrence must not dispatch twice"
        );
        again.shutdown().expect("second shutdown");
    }
}

fn start_stream_with_foreground_sibling(h: &mut Harness, cid: &AgentId) {
    start_stream_round(
        h,
        cid,
        vec![("stream-call", "streaming"), ("block-call", "blocking")],
    );
}

/// Release the test's native adjacency barrier before inspecting model context.
fn finish_stream_sibling(h: &mut Harness) {
    h.handle_extension_event_inner(
        &crate::test_connection_id("stream-worker"),
        Event::ToolResultReported(final_tool_result("block-call", "blocking", "sibling done")),
    )
    .expect("sibling completion");
}

/// Arbitrary opted-in producers cannot move an unbounded terminal payload into
/// retained publication custody. The canonical bounded text keeps final
/// diagnostics and process status while ignoring forged harness capture fields.
#[test]
fn streamed_terminal_capture_bounds_payload_and_preserves_process_outcome() {
    for (error, typed) in [(false, false), (true, false), (false, true), (true, true)] {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path().join("state")).expect("start");
        h.config.selected_model = Some("test/model".into());
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        start_stream_with_foreground_sibling(&mut h, &cid);
        let output = format!(
            "first-diagnostic {} last-diagnostic",
            "é".repeat(512 * 1024),
        );
        let details = if typed {
            let facts = if error {
                tau_proto::ShellProcessFacts::timed_out(None, Some(15)).expect("timeout facts")
            } else {
                tau_proto::ShellProcessFacts::exited(7)
            };
            tau_proto::ToolOutput::new()
                .body(output)
                .shell_process_facts(facts)
                .into_cbor()
                .expect("typed tool output")
        } else {
            CborValue::Map(vec![
                (
                    CborValue::Text(if error { "exit_code" } else { "status" }.into()),
                    CborValue::Integer(7.into()),
                ),
                (
                    CborValue::Text("termination_reason".into()),
                    CborValue::Text("exit".into()),
                ),
                (CborValue::Text("output".into()), CborValue::Text(output)),
            ])
        };
        let expected = if error {
            tau_proto::ShellProcessOutcome::from_error_details(&details)
        } else {
            tau_proto::ShellProcessOutcome::from_result(&details)
        }
        .expect("producer process metadata");
        let forged = Some(tau_proto::ToolFinalOutput {
            outcome: None,
            text: "forged capture is ignored".into(),
            omitted_bytes: 0,
        });
        let event = if error {
            Event::ToolErrorReported(tau_proto::ToolError {
                captured_output: forged,
                call_id: "stream-call".into(),
                tool_name: ToolName::new("streaming"),
                tool_type: tau_proto::ToolType::Function,
                message: "producer failed".into(),
                details: Some(details),
                presentation: Default::default(),
                display: None,
                originator: tau_proto::PromptOriginator::User,
            })
        } else {
            let mut result = final_tool_result("stream-call", "streaming", "");
            result.result = details;
            result.captured_output = forged;
            Event::ToolResultReported(result)
        };
        h.handle_extension_event_inner(&crate::test_connection_id("stream-worker"), event)
            .expect("producer terminal");
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records");
        let terminal = records
            .iter()
            .find_map(|record| match &record.event {
                Event::ProviderToolResult(result) if result.call_id.as_str() == "stream-call" => {
                    Some(&record.event)
                }
                Event::ProviderToolError(error) if error.call_id.as_str() == "stream-call" => {
                    Some(&record.event)
                }
                _ => None,
            })
            .expect("canonical terminal");
        let captured = match terminal {
            Event::ProviderToolResult(result) => result.captured_output.as_ref(),
            Event::ProviderToolError(error) => error.captured_output.as_ref(),
            _ => unreachable!(),
        }
        .expect("harness capture");
        assert!(captured.text.len() <= tau_proto::MAX_TOOL_OUTPUT_FINAL_BYTES);
        assert!(captured.omitted_bytes > 1000 * 1024);
        assert!(captured.text.contains("first-diagnostic"));
        assert!(captured.text.contains("last-diagnostic"));
        assert!(!captured.text.contains("forged capture"));
        assert!(serde_json::to_vec(terminal).expect("terminal size").len() < 20 * 1024);
        assert_eq!(
            tau_proto::ShellProcessOutcome::from_terminal_event(terminal),
            Some(expected),
            "error={error}, typed={typed}"
        );
        finish_stream_sibling(&mut h);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("closed records");
        let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold capture");
        let source = materialized_source_text(&cold);
        assert!(source.contains("first-diagnostic"));
        assert!(!source.contains("forged capture"));
    }
}

/// Foreground cancellation captures available diagnostics within the final
/// allowance, rejects forged capture authority, and replays the same source.
#[test]
fn streamed_cancellation_preserves_bounded_available_final_source() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    start_stream_with_foreground_sibling(&mut h, &cid);
    h.handle_extension_event_inner(
        &crate::test_connection_id("stream-worker"),
        Event::ToolCancelledReported(tau_proto::ToolCancelled {
            output: Some(format!(
                "first-cancel-diagnostic {} last-cancel-diagnostic",
                "x".repeat(1024 * 1024)
            )),
            captured_output: Some(tau_proto::ToolFinalOutput {
                outcome: None,
                text: "forged source".into(),
                omitted_bytes: 0,
            }),
            call_id: "stream-call".into(),
            tool_name: ToolName::new("streaming"),
            tool_type: tau_proto::ToolType::Function,
            presentation: Default::default(),
            display: None,
        }),
    )
    .expect("cancelled report");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let cancelled = records
        .iter()
        .find_map(|record| match &record.event {
            Event::ToolCancelled(cancelled) if cancelled.call_id.as_str() == "stream-call" => {
                Some(cancelled)
            }
            _ => None,
        })
        .expect("canonical cancellation");
    assert!(
        cancelled.output.is_none(),
        "raw producer text must leave terminal custody"
    );
    let capture = cancelled.captured_output.as_ref().expect("capture");
    assert!(capture.text.len() <= tau_proto::MAX_TOOL_OUTPUT_FINAL_BYTES);
    assert!(capture.omitted_bytes > 1000 * 1024);
    assert!(capture.text.contains("first-cancel-diagnostic"));
    assert!(capture.text.contains("last-cancel-diagnostic"));
    assert!(!capture.text.contains("forged source"));
    finish_stream_sibling(&mut h);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("closed cancellation");
    let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("replay");
    let source = materialized_source_text(&cold);
    assert!(source.contains("first-cancel-diagnostic"));
    assert!(!source.contains("final capture unavailable"));
}

fn start_stream_round(
    h: &mut Harness,
    cid: &AgentId,
    calls: Vec<(&str, &str)>,
) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let frames = connect_ready_configured_extension(
        h,
        "stream-worker",
        "stream-worker",
        tau_proto::ClientKind::Tool,
    );
    let mut stream = shared_test_tool_spec("streaming");
    stream.background_support = Some(tau_proto::BackgroundSupport::MinForegroundSeconds(60));
    stream
        .tags
        .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
    let sibling = scheduled_test_tool_spec("blocking", tau_proto::BackgroundSupport::Never);
    declare_stream_round(h, cid, vec![stream, sibling], calls);
    frames
}

fn declare_stream_round(
    h: &mut Harness,
    cid: &AgentId,
    specs: Vec<ToolSpec>,
    calls: Vec<(&str, &str)>,
) {
    let connection = crate::test_connection_id("stream-worker");
    for spec in &specs {
        h.tool_routing.registry.register(&connection, spec.clone());
    }
    let prompt = test_agent_prompt_id("stream-with-sibling");
    seed_agent_thinking(h, cid, prompt.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt.clone(), cid.clone());
    h.prompt_coordination
        .prompt_runtime
        .tool_specs
        .insert(prompt.clone(), specs);
    let mut response =
        provider_text_response(&prompt, durable_agent_id_for_conversation(h, cid), "");
    response.output_items = calls
        .into_iter()
        .map(|(id, name)| {
            ContextItem::ToolCall(ToolCallItem {
                call_id: id.into(),
                name: ToolName::new(name),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            })
        })
        .collect();
    response.stop_reason = tau_proto::ProviderStopReason::ToolCalls;
    h.handle_provider_response_finished(response)
        .expect("declare sibling round");
}

/// Reports must belong to the configured invocation owner. Peers cannot bypass
/// that check by publishing an already-canonical source occurrence.
#[test]
fn tool_output_rejects_foreign_reports_and_peer_canonical_facts() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    start_stream_with_foreground_sibling(&mut h, &cid);
    connect_ready_configured_extension(
        &mut h,
        "other-worker",
        "other-worker",
        tau_proto::ClientKind::Tool,
    );
    let reference = h
        .persisted_tool_call_ref(&cid, &"stream-call".into())
        .expect("declaration");
    let report = tau_proto::ToolOutputReport {
        call_id: "stream-call".into(),
        tool_name: ToolName::new("producer_alias"),
        sequence: 0,
        text: "owned bytes".to_owned(),
        omitted_bytes: 0,
    };
    h.handle_extension_event_inner(
        &crate::test_connection_id("other-worker"),
        Event::ToolOutputReported(report.clone()),
    )
    .expect("foreign report");
    h.handle_extension_event_inner(
        &crate::test_connection_id("stream-worker"),
        Event::ToolOutputUpdated(tau_proto::ToolOutputUpdate {
            call: reference,
            output: report.clone(),
        }),
    )
    .expect("peer canonical attempt");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    assert!(
        !records
            .iter()
            .any(|record| matches!(record.event, Event::ToolOutputUpdated(_)))
    );
    h.handle_extension_event_inner(
        &crate::test_connection_id("stream-worker"),
        Event::ToolOutputReported(report.clone()),
    )
    .expect("owned report");
    h.handle_extension_event_inner(
        &crate::test_connection_id("stream-worker"),
        Event::ToolOutputReported(report),
    )
    .expect("duplicate owned report");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("accepted records");
    let updates: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ToolOutputUpdated(update) => Some(update),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].output.tool_name.as_str(), "streaming");
}

/// Every wait mode applies the same owner-wide nonterminal mask, including
/// output queued before registration. Capture continues and actual completion
/// still settles the wait exactly once. Use the real dir_lock declaration's
/// tags so this also covers its producer opt-in, without cloning the matrix.
#[test]
fn complete_only_filters_queued_and_live_updates_in_each_wait_mode() {
    for mode in ["exact", "all", "any", "input"] {
        for queued_first in [false, true] {
            for complete_only in [false, true] {
                let td = TempDir::new().expect("tempdir");
                let mut h = echo_harness(td.path().join("state")).expect("start");
                h.config.selected_model = Some("test/model".into());
                let connection = crate::test_connection_id("stream-worker");
                connect_ready_configured_extension(
                    &mut h,
                    "stream-worker",
                    "stream-worker",
                    tau_proto::ClientKind::Tool,
                );
                let mut spec = instant_background_test_tool_spec("streaming");
                spec.tags = h
                    .tool_routing
                    .registry
                    .all_tools()
                    .into_iter()
                    .find(|tool| tool.name.as_str() == "dir_lock")
                    .expect("real shell dir_lock registration")
                    .tags
                    .clone();
                h.tool_routing.registry.register(&connection, spec.clone());
                let cid = ensure_test_user_agent(&mut h);
                h.prompt_coordination
                    .prompt_runtime
                    .tool_specs
                    .insert(test_agent_prompt_id("sp-background-stream"), vec![spec]);
                start_background_tool_and_finish_placeholder_turn(
                    &mut h,
                    &cid,
                    "background-stream",
                    "streaming",
                );
                seed_assistant_tool_round(&mut h, &cid, &[("waiting-stream", "wait")]);
                let update = Event::ToolOutputReported(tau_proto::ToolOutputReport {
                    call_id: "background-stream".into(),
                    tool_name: ToolName::new("streaming"),
                    sequence: 0,
                    text: "visible even with completion-only mask".to_owned(),
                    omitted_bytes: 0,
                });
                if queued_first {
                    h.handle_extension_event_inner(&connection, update.clone())
                        .expect("queued update");
                }
                let mut arguments = vec![(
                    CborValue::Text("complete_only".to_owned()),
                    CborValue::Bool(complete_only),
                )];
                match mode {
                    "exact" => arguments.push((
                        CborValue::Text("tool_call_id".to_owned()),
                        CborValue::Text("background-stream".to_owned()),
                    )),
                    "all" => arguments.push((
                        CborValue::Text("tool_call_ids".to_owned()),
                        CborValue::Array(vec![CborValue::Text("background-stream".to_owned())]),
                    )),
                    "input" => arguments.push((
                        CborValue::Text("timeout_minutes".to_owned()),
                        CborValue::Integer(1.into()),
                    )),
                    "any" => {}
                    _ => unreachable!("closed test modes"),
                }
                let wait = AgentToolCall {
                    call_ref: h.persisted_tool_call_ref(&cid, &"waiting-stream".into()),
                    id: "waiting-stream".into(),
                    name: ToolName::new("wait"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Map(arguments),
                };
                h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
                    .expect("install wait");
                if !queued_first {
                    h.handle_extension_event_inner(&connection, update)
                        .expect("live update");
                }
                assert_eq!(tool_result_count(&h, "waiting-stream"), 0);
                let deadline = h
                    .next_notification_delivery_deadline()
                    .expect("update deadline");
                h.process_notification_delivery_deadlines_at(deadline);
                assert_eq!(
                    tool_result_count(&h, "waiting-stream"),
                    usize::from(!complete_only),
                    "{mode}, queued={queued_first}, complete_only={complete_only}"
                );
                assert_eq!(h.suppresses_tool_update_wakes(&cid), complete_only);
                if complete_only {
                    h.flush_pending_input(&cid);
                    assert_eq!(h.next_notification_delivery_deadline(), None);
                    assert_eq!(tool_result_count(&h, "waiting-stream"), 0);
                }
                if !complete_only && mode != "input" {
                    assert!(
                        event_log_contains_any_source(&h, |event| matches!(
                            event,
                            Event::ToolResult(result) if result.call_id.as_str() == "waiting-stream"
                                && result.result == CborValue::Text(
                                    "interrupted: partial_tool_output\ncause: background-stream".into())
                        )),
                        "{mode}, queued_first={queued_first}: exact source receipt"
                    );
                }
                let agent = durable_agent_id_for_conversation(&h, &cid);
                let tree = h
                    .session_runtime
                    .agent_store
                    .agent(agent.as_str())
                    .expect("tree");
                let records = h
                    .session_runtime
                    .agent_store
                    .snapshot_agent_events_for_test(agent.as_str())
                    .expect("accepted update");
                assert!(records.iter().any(|record| matches!(&record.event,
                    Event::ToolOutputUpdated(update) if update.output.text
                        .contains("visible even with completion-only mask"))));
                assert!(
                    materialized_source_text(tree)
                        .contains("visible even with completion-only mask")
                        || tree.pending_tool_output_residencies().next().is_some()
                );
                h.handle_extension_event_inner(
                    &connection,
                    Event::ToolResultReported(final_tool_result(
                        "background-stream",
                        "streaming",
                        "completed source",
                    )),
                )
                .expect("actual completion");
                if mode == "input" && complete_only {
                    assert_eq!(tool_result_count(&h, "waiting-stream"), 0);
                    let deadline = h
                        .next_notification_delivery_deadline()
                        .expect("unsolicited completion deadline");
                    h.process_notification_delivery_deadlines_at(deadline);
                }
                assert_eq!(
                    tool_result_count(&h, "waiting-stream"),
                    1,
                    "{mode}: terminal once"
                );
                assert!(!h.suppresses_tool_update_wakes(&cid), "{mode}: retire mask");
            }
        }
    }
}

/// Excess declarations produce bounded admission controls, not additional
/// capture buffers or effects. These controls are declaration-sized overhead,
/// separate from the 32 captured-source context slots.
#[test]
fn excess_stream_declarations_reject_before_effects_with_tiny_controls() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let ids: Vec<_> = (0..128).map(|index| format!("stream-{index}")).collect();
    let worker = start_stream_round(
        &mut h,
        &cid,
        ids.iter().map(|id| (id.as_str(), "streaming")).collect(),
    );
    let mut starts = worker
        .lock()
        .expect("worker frames")
        .iter()
        .filter_map(|frame| match peel_inner_event(&frame.frame) {
            Some(Event::ToolStarted(start)) => Some(start.call_id.as_str().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    starts.sort_unstable();
    let mut admitted = ids[..32].to_vec();
    admitted.sort_unstable();
    assert_eq!(starts, admitted);
    assert_eq!(h.tool_routing.tool_runtime.output.lanes.len(), 32);
    assert_eq!(h.tool_routing.tool_runtime.output.residencies.len(), 32);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let rejected: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderToolError(error) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(rejected.len(), 96);
    assert_eq!(rejected[0].call_id, "stream-32");
    for error in &rejected {
        assert_eq!(
            error.message,
            "Concurrent tool-output capacity is full; wait for a running call before retrying."
        );
        assert!(error.details.is_none());
        assert!(
            error
                .display
                .as_ref()
                .is_none_or(|display| display.args.is_empty())
        );
        assert!(serde_json::to_vec(error).expect("tiny rejection").len() < 1024);
        assert!(
            !h.tool_routing
                .tool_runtime
                .pending_tool_providers
                .contains_key(&error.call_id)
        );
    }
    assert!(
        !records
            .iter()
            .any(|record| matches!(record.event, Event::ToolOutputUpdated(_)))
    );
    let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold rejected round");
    for error in rejected {
        assert!(cold.pending_terminal_tool_result(&error.call_id).is_some());
        let capture = error.captured_output.as_ref().expect("rejection control");
        assert!(
            capture.text.len() < 512,
            "control must not copy arguments or captured output"
        );
    }
}

/// Runtime removal releases capture slots even if a terminal had left deferred
/// context behind another foreground call.
#[test]
fn removing_stream_owner_releases_its_output_slots() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    start_stream_with_foreground_sibling(&mut h, &cid);
    h.handle_extension_event_inner(
        &crate::test_connection_id("stream-worker"),
        Event::ToolResultReported(final_tool_result(
            "stream-call",
            "streaming",
            "deferred tail",
        )),
    )
    .expect("stream final");
    assert_eq!(h.tool_routing.tool_runtime.output.residencies.len(), 1);
    h.remove_agent(&cid);
    assert!(h.tool_routing.tool_runtime.output.residencies.is_empty());
    assert!(h.tool_routing.tool_runtime.output.lanes.is_empty());
}

/// A later completion cannot discard an accepted report while its canonical
/// append waits for capacity. Retry reuses interceptor approval exactly once.
#[test]
fn rejected_stream_head_retries_before_terminal_without_reinterception() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    start_stream_with_foreground_sibling(&mut h, &cid);
    let connection = crate::test_connection_id("stream-worker");
    let _interceptor = connect_test_tool(&mut h, "output-interceptor");
    h.handle_extension_event(
        "output-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::TOOL_OUTPUT_UPDATED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept canonical output");
    h.handle_extension_event_inner(
        &connection,
        Event::ToolOutputReported(tau_proto::ToolOutputReport {
            call_id: "stream-call".into(),
            tool_name: ToolName::new("streaming"),
            sequence: 0,
            text: "retained before completion".to_owned(),
            omitted_bytes: 0,
        }),
    )
    .expect("report output");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "output-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("approve rejected output");
    h.handle_extension_event_inner(
        &connection,
        Event::ToolResultReported(final_tool_result(
            "stream-call",
            "streaming",
            "terminal after retained head",
        )),
    )
    .expect("report terminal");
    h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .background_selected(&"stream-call".into())
    );
    h.handle_extension_event_inner(
        &connection,
        Event::ToolOutputReported(tau_proto::ToolOutputReport {
            call_id: "stream-call".into(),
            tool_name: ToolName::new("streaming"),
            sequence: 1,
            text: "late report is not accepted".to_owned(),
            omitted_bytes: 0,
        }),
    )
    .expect("late report");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("blocked records");
    assert!(!records.iter().any(|record| matches!(&record.event,
        Event::ProviderToolResult(result) if result.call_id.as_str() == "stream-call"
    )));
    h.retry_tool_outputs(&cid);
    assert!(
        h.runtime_io.publication.pending_intercept.is_none(),
        "retry must not reintercept"
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("accepted records");
    let ordered: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ToolOutputUpdated(update) if update.output.call_id.as_str() == "stream-call" => {
                Some("output")
            }
            Event::ProviderToolResult(result) if result.call_id.as_str() == "stream-call" => {
                Some("terminal")
            }
            _ => None,
        })
        .collect();
    assert_eq!(ordered, ["output", "terminal"]);
    finish_stream_sibling(&mut h);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("closed records");
    let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold output");
    let source = materialized_source_text(&cold);
    assert_eq!(source.matches("retained before completion").count(), 1);
    assert_eq!(source.matches("terminal after retained head").count(), 1);
    assert!(!source.contains("late report"));
    assert!(
        source.find("retained before completion") < source.find("terminal after retained head")
    );
}

/// A deadline reservation made while the producer terminal report is parked
/// must route success, error, and cancellation behind the placeholder. The
/// report's earlier arrival does not authorize a second foreground closure.
#[test]
fn parked_terminal_report_honors_reserved_background_lane() {
    for outcome in 0..3 {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path().join("state")).expect("start");
        h.config.selected_model = Some("test/model".into());
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
        let interceptor = connect_test_tool(&mut h, "terminal-interceptor");
        let dual = tau_proto::ToolOutput::new()
            .body("machine-only capture")
            .stream_tail("reserved-tail")
            .into_cbor()
            .expect("dual report");
        let (selector, terminal) = match outcome {
            0 => (
                tau_proto::EventName::TOOL_RESULT_REPORTED,
                Event::ToolResultReported(tau_proto::ToolResult {
                    result: dual,
                    ..final_tool_result("stream-call", "streaming", "")
                }),
            ),
            1 => (
                tau_proto::EventName::TOOL_ERROR_REPORTED,
                Event::ToolErrorReported(tau_proto::ToolError {
                    call_id: "stream-call".into(),
                    tool_name: ToolName::new("streaming"),
                    tool_type: tau_proto::ToolType::Function,
                    message: "reserved-error".into(),
                    details: Some(dual),
                    captured_output: None,
                    presentation: Default::default(),
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                }),
            ),
            _ => (
                tau_proto::EventName::TOOL_CANCELLED_REPORTED,
                Event::ToolCancelledReported(tau_proto::ToolCancelled {
                    call_id: "stream-call".into(),
                    tool_name: ToolName::new("streaming"),
                    tool_type: tau_proto::ToolType::Function,
                    output: Some("reserved-tail".into()),
                    captured_output: None,
                    presentation: Default::default(),
                    display: None,
                }),
            ),
        };
        h.handle_extension_event(
            "terminal-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(selector.clone())],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept report");
        h.handle_extension_event_inner(&crate::test_connection_id("stream-worker"), terminal)
            .expect("park report");
        let mut intercepted = interceptor
            .lock()
            .expect("interceptor sink")
            .iter()
            .find_map(|frame| match &frame.frame {
                tau_proto::HarnessOutputMessage::InterceptRequest(request) => {
                    Some(request.event.clone())
                }
                _ => None,
            })
            .expect("delivered report");
        let visible = serde_json::to_string(&intercepted).expect("interceptor payload");
        assert!(visible.contains("reserved-tail"));
        assert_eq!(
            visible.contains("machine-only"),
            !matches!(intercepted.as_ref(), Event::ToolCancelledReported(_))
        );
        // Invalid replacement details must fall back to the complete original.
        let action = if let Event::ToolErrorReported(error) = intercepted.as_mut() {
            error.message = "invalid replacement".into();
            let Some(tau_proto::CborValue::Map(fields)) = &mut error.details else {
                unreachable!()
            };
            fields.push(("shell_capture".into(), tau_proto::CborValue::Null));
            InterceptAction::Pass(Some(intercepted))
        } else {
            InterceptAction::Pass(None)
        };
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        assert!(
            h.tool_routing
                .tool_runtime
                .tool_turn
                .background_selected(&"stream-call".into())
        );
        assert!(
            !h.tool_routing
                .tool_runtime
                .tool_turn
                .is_backgrounded(&"stream-call".into())
        );
        h.handle_extension_event(
            "terminal-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
        )
        .expect("release report before queued placeholder");
        let events = event_log_events(&h);
        let committed = events
            .iter()
            .find(|event| event.name() == selector)
            .expect("committed report");
        let observed = serde_json::to_string(committed).expect("observer payload");
        assert!(observed.contains("reserved-tail"));
        assert!(!observed.contains("machine-only"));
        assert!(!observed.contains("invalid replacement"));
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records");
        let placeholders = records.iter().filter(|record| matches!(&record.event,
            Event::ProviderToolResult(result) if result.call_id.as_str() == "stream-call" && result.kind == ToolResultKind::BackgroundPlaceholder)).count();
        assert_eq!(placeholders, 1);
        assert!(!records.iter().any(|record| match &record.event {
            Event::ProviderToolResult(result) =>
                result.call_id.as_str() == "stream-call" && result.kind == ToolResultKind::Final,
            Event::ProviderToolError(error) => error.call_id.as_str() == "stream-call",
            Event::ToolCancelled(cancelled) => cancelled.call_id.as_str() == "stream-call",
            _ => false,
        }));
        assert_eq!(
            records
                .iter()
                .filter(|record| match &record.event {
                    Event::ToolBackgroundResult(result) => result.call_id.as_str() == "stream-call",
                    Event::ToolBackgroundError(error) => error.call_id.as_str() == "stream-call",
                    _ => false,
                })
                .count(),
            1
        );
        let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold background");
        let source = materialized_source_text(&cold);
        assert_eq!(source.matches("reserved-tail").count(), 1);
        assert!(!source.contains("machine-only"));
        assert!(source.contains("<tool_output "));
        assert!(
            h.tool_routing
                .tool_runtime
                .pending_background_completions
                .is_empty()
        );
    }
}

/// Completion cannot reuse output capacity while another native call still
/// prevents its accepted source occurrences from entering the context.
#[test]
fn streamed_terminal_holds_residency_until_foreground_sibling_closes() {
    check_sibling_closure(false);
    check_sibling_closure(true);
}

fn check_sibling_closure(restore: bool) {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    start_stream_with_foreground_sibling(&mut h, &cid);
    let connection = crate::test_connection_id("stream-worker");
    let reference = h
        .persisted_tool_call_ref(&cid, &"stream-call".into())
        .expect("stream declaration");
    assert_eq!(h.tool_routing.tool_runtime.output.residencies.len(), 1);
    h.handle_extension_event_inner(
        &connection,
        Event::ToolOutputReported(tau_proto::ToolOutputReport {
            call_id: "stream-call".into(),
            tool_name: ToolName::new("streaming"),
            sequence: 0,
            text: "first accepted bytes".to_owned(),
            omitted_bytes: 0,
        }),
    )
    .expect("output");
    h.handle_extension_event_inner(
        &connection,
        Event::ToolResultReported(final_tool_result(
            "stream-call",
            "streaming",
            "final diagnostic",
        )),
    )
    .expect("stream terminal");
    assert!(
        !h.tool_routing
            .tool_runtime
            .output
            .lanes
            .contains_key("stream-call")
    );
    assert_eq!(h.tool_routing.tool_runtime.output.residencies.len(), 1);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("deferred records");
    let cold =
        tau_core::AgentTree::try_from_events(agent.clone(), &records).expect("cold deferred");
    assert!(cold.tool_output_needs_residency(reference));
    assert!(cold.tool_output_is_native(reference));
    assert!(h.derive_replay_message_wakes(agent.as_str()).is_empty());
    assert!(
        !h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .iter()
            .any(|wake| matches!(wake.source, PendingMessageWakeSource::ToolOutput { .. }))
    );
    assert!(
        materialized_source_text(&cold).is_empty(),
        "sibling must defer source placement"
    );
    assert!(records.iter().any(|record| matches!(&record.event,
        Event::ToolOutputUpdated(update) if update.output.text.contains("first accepted bytes"))));
    assert!(records.iter().any(|record| matches!(&record.event,
        Event::ProviderToolResult(result) if result.captured_output.as_ref()
            .is_some_and(|capture| capture.text.contains("final diagnostic")))));
    if restore {
        // Cold custody blocks new captures without minting slots or processes.
        h.tool_routing.tool_runtime.output.residencies.clear();
        let session = h.session_runtime.current_session_id.clone();
        h.restore_tool_output_residencies(&session);
        assert!(h.tool_routing.tool_runtime.output.residencies.is_empty());
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .restored_tool_output_debt
        );
    } else {
        assert_eq!(h.tool_routing.tool_runtime.output.residencies.len(), 1);
    }
    h.handle_extension_event_inner(
        &connection,
        Event::ToolResultReported(final_tool_result(
            "block-call",
            "blocking",
            "sibling complete",
        )),
    )
    .expect("sibling terminal");
    assert!(h.tool_routing.tool_runtime.output.residencies.is_empty());
    assert!(
        !h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .restored_tool_output_debt
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("closed records");
    let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold closed");
    assert!(!cold.tool_output_needs_residency(reference));
    let source = materialized_source_text(&cold);
    assert_eq!(source.matches("first accepted bytes").count(), 1);
    assert_eq!(source.matches("final diagnostic").count(), 1);
    assert!(source.find("first accepted bytes") < source.find("final diagnostic"));
}

/// A provider cannot grant itself streaming authority. A silent opted-in call
/// keeps its frozen policy across registry changes and runtime-free repair.
#[test]
fn silent_stream_policy_is_frozen_and_repair_uses_durable_declaration() {
    for streamed in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path().join("state")).expect("start");
        h.config.selected_model = Some("test/model".into());
        connect_ready_configured_extension(
            &mut h,
            "stream-worker",
            "stream-worker",
            tau_proto::ClientKind::Tool,
        );
        let connection = crate::test_connection_id("stream-worker");
        let mut spec = shared_test_tool_spec("silent_work");
        if streamed {
            spec.tags
                .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
        }
        h.tool_routing.registry.register(&connection, spec.clone());
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        let prompt = test_agent_prompt_id("silent-stream");
        seed_agent_thinking(&mut h, &cid, prompt.as_str());
        h.prompt_coordination
            .prompt_runtime
            .agents
            .insert(prompt.clone(), cid.clone());
        h.prompt_coordination
            .prompt_runtime
            .tool_specs
            .insert(prompt.clone(), vec![spec]);
        let mut response = provider_text_response(&prompt, agent.clone(), "");
        response.output_items = vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "silent-call".into(),
            name: ToolName::new("silent_work"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(Vec::new()),
            raw_arguments_json: None,
            responses_envelope: None,
        })];
        response.stop_reason = tau_proto::ProviderStopReason::ToolCalls;
        // The untrusted claim is deliberately opposite to the frozen spec.
        response.streamed_tool_items = if streamed { Vec::new() } else { vec![0] };
        h.handle_provider_response_finished(response)
            .expect("declare silent call");
        let reference = h
            .persisted_tool_call_ref(&cid, &"silent-call".into())
            .expect("durable declaration");
        assert_eq!(
            h.tool_call_streams_output(&cid, &"silent-call".into()),
            streamed
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records");
        let cold = tau_core::AgentTree::try_from_events(agent.clone(), &records)
            .expect("cold declaration");
        assert_eq!(cold.tool_output_is_streamed(reference), streamed);
        assert!(
            !records
                .iter()
                .any(|record| matches!(record.event, Event::ToolOutputUpdated(_)))
        );

        h.tool_routing.registry.unregister_connection(&connection);
        h.tool_routing.tool_runtime.output.lanes.clear();
        let session = h.session_runtime.current_session_id.clone();
        assert_eq!(h.repair_restored_foreground_tool_calls(&session), 1);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("repaired records");
        let errors: Vec<_> = records
            .iter()
            .filter_map(|record| match &record.event {
                Event::ProviderToolError(error) if error.call_id.as_str() == "silent-call" => {
                    Some(error)
                }
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].presentation == tau_proto::ToolResultPresentation::NativeCapturedOutput,
            streamed,
        );
        let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold repair");
        assert_eq!(!materialized_source_text(&cold).is_empty(), streamed);
        assert!(!cold.tool_output_needs_residency(reference));
        assert!(!cold.has_open_foreground_tool_round());
        assert_eq!(h.repair_restored_foreground_tool_calls(&session), 0);
    }
}

fn stream_update(h: &mut Harness, id: &str, sequence: u64) {
    h.handle_extension_event_inner(
        &crate::test_connection_id("stream-worker"),
        Event::ToolOutputReported(tau_proto::ToolOutputReport {
            call_id: id.into(),
            tool_name: ToolName::new("streaming"),
            sequence,
            text: format!("frame-{sequence}"),
            omitted_bytes: 0,
        }),
    )
    .expect("report");
}

fn stream_done(h: &mut Harness) {
    h.handle_extension_event_inner(
        &crate::test_connection_id("stream-worker"),
        Event::ToolResultReported(final_tool_result(
            "stream-call",
            "streaming",
            "final-source",
        )),
    )
    .expect("finish");
}

pub(super) fn stream_navigate(h: &mut Harness, cid: &AgentId, target: tau_proto::AgentHead) {
    h.handle_ui_navigate_tree(
        crate::harness::harness_connection_id(),
        tau_proto::UiNavigateTree {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(durable_agent_id_for_conversation(h, cid)),
            target: match target {
                tau_proto::AgentHead::Root => tau_proto::UiTreeNavigationTarget::Root,
                tau_proto::AgentHead::Node(id) => tau_proto::UiTreeNavigationTarget::Node(id),
            },
        },
    )
    .expect("navigate");
}

fn assert_stream_drained(h: &Harness, cid: &AgentId, frames: usize, success: bool) {
    let agent = durable_agent_id_for_conversation(h, cid);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let ordered: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderToolResult(result) if result.call_id.as_str() == "stream-call" => {
                assert_eq!(result.kind, ToolResultKind::BackgroundPlaceholder);
                Some("placeholder")
            }
            Event::ToolBackgroundResult(_) => Some("success"),
            Event::ToolBackgroundError(_) => Some("disconnect"),
            _ => None,
        })
        .collect();
    assert_eq!(
        ordered,
        [
            "placeholder",
            if success { "success" } else { "disconnect" }
        ]
    );
    let terminal = records
        .iter()
        .find(|record| {
            matches!(
                record.event,
                Event::ToolBackgroundResult(_) | Event::ToolBackgroundError(_)
            )
        })
        .expect("terminal");
    assert_eq!(
        h.wait_tool_terminal_observation(cid, &"stream-call".into()),
        Some(terminal.observation_id)
    );
    let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("replay");
    let live = agent_tree_for_conversation(h, cid);
    for tree in [live, &cold] {
        assert_eq!(tree.head(), live.head());
        assert_eq!(
            tree.head(),
            h.agent_runtime.agent_registry.agents[cid].identity.head
        );
        assert!(!tree.has_open_foreground_tool_round());
        let text = materialized_source_text(tree);
        assert_eq!(text.matches("frame-").count(), frames, "{text}");
        assert_eq!(
            text.matches("final-source").count(),
            usize::from(success),
            "{text}"
        );
        let mut last = tree
            .terminal_tool_result_node_id(&"stream-call".into())
            .expect("aggregate");
        for record in &records {
            if matches!(
                record.event,
                Event::ToolOutputUpdated(_)
                    | Event::ToolBackgroundResult(_)
                    | Event::ToolBackgroundError(_)
            ) {
                let node = tree
                    .node_for_durable_event_seq(record.seq)
                    .expect("materialized");
                assert!(tree.is_ancestor_head(
                    tau_proto::AgentHead::Node(node),
                    h.selected_head_for_agent(cid).expect("selection")
                ));
                assert!(tree.is_ancestor_head(
                    tau_proto::AgentHead::Node(last),
                    tau_proto::AgentHead::Node(node)
                ));
                last = node;
            }
        }
    }
    let runtime = &h.tool_routing.tool_runtime;
    assert!(runtime.output.pending_placeholders.is_empty());
    assert!(runtime.pending_background_completions.is_empty());
    assert!(runtime.pending_terminal_observations.is_empty());
    assert!(runtime.retained_terminals.is_empty());
    assert!(runtime.output.lanes.is_empty());
    assert!(runtime.output.residencies.is_empty());
    assert!(!runtime.tool_agents.contains_key("stream-call"));
}

/// Even a second rejection must not let a prepared terminal overtake the
/// reserved foreground closure. No producer activity is needed to recover.
#[test]
fn stream_placeholder_capacity_barrier() {
    for (partial, success) in [(false, true), (false, false), (true, true)] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
        if partial {
            reject_next_semantic_admission(&h);
            stream_update(&mut h, "stream-call", 0);
        }
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("owner")
            .reject_admissions_after_for_test(1, 1);
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        assert!(
            h.tool_routing
                .tool_runtime
                .output
                .pending_placeholders
                .contains_key("stream-call")
        );
        if success {
            stream_done(&mut h);
        }
        h.handle_disconnect(&crate::test_connection_id("stream-worker"));
        if partial {
            h.retry_tool_outputs(&cid);
        }
        reject_next_semantic_admission(&h);
        h.handle_publication_capacity_ready();
        assert!(agent_tree_for_conversation(&h, &cid).has_open_foreground_tool_round());
        assert!(!event_log_events(&h).iter().any(|e| matches!(
            e,
            Event::ToolBackgroundResult(_) | Event::ToolBackgroundError(_)
        )));
        h.handle_publication_capacity_ready();
        h.handle_publication_capacity_ready();
        finish_stream_continuation(&mut h, &cid);
        assert_stream_drained(&h, &cid, usize::from(partial), success);
    }
}

pub(super) fn finish_stream_continuation(h: &mut Harness, cid: &AgentId) {
    let prompt = active_prompt_for(h, cid);
    let agent = durable_agent_id_for_conversation(h, cid);
    h.handle_provider_response_finished(provider_text_response(&prompt, agent, "continued"))
        .expect("continuation");
}

/// A deferred output retry must follow the placeholder and respect the
/// marked inference already dispatched from that result.
#[test]
fn stream_retry_follows_placeholder() {
    for during_inference in [true, false] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
        reject_next_semantic_admission(&h);
        stream_update(&mut h, "stream-call", 0);
        assert!(h.retained_tool_terminal_agents().contains(&cid));
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        if !during_inference {
            finish_stream_continuation(&mut h, &cid);
        }
        let parent = h.selected_head_for_agent(&cid).expect("selection");
        h.handle_publication_capacity_ready();
        let agent = durable_agent_id_for_conversation(&h, &cid);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records");
        let update = records
            .iter()
            .find(|r| matches!(r.event, Event::ToolOutputUpdated(_)))
            .expect("update");
        assert_eq!(update.parent, tau_core::AgentEventParent::from_head(parent));
        if during_inference {
            assert_eq!(h.selected_head_for_agent(&cid), Some(parent));
            assert!(
                agent_tree_for_conversation(&h, &cid)
                    .node_for_durable_event_seq(update.seq)
                    .is_none()
            );
            finish_stream_continuation(&mut h, &cid);
        }
        stream_done(&mut h);
        assert_stream_drained(&h, &cid, 1, true);
    }
}

/// A rewind to the aggregate or root parks the stream until the prefix is
/// reselected, even after disconnect. A rejected rewind leaves it draining.
#[test]
fn stream_waits_for_its_materialized_prefix() {
    for (rewind, frames, success) in [
        ("root", 2, false),
        ("root", 0, true),
        ("root", 0, false),
        ("root", 2, true),
        ("declaration", 2, true),
        ("aggregate", 2, true),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
        let declaration = h.selected_head_for_agent(&cid).expect("selection");
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        let aggregate = h.selected_head_for_agent(&cid).expect("selection");
        finish_stream_continuation(&mut h, &cid);
        let first = if rewind == "root" {
            0
        } else {
            stream_update(&mut h, "stream-call", 0);
            1
        };
        let prefix = h.selected_head_for_agent(&cid).expect("selection");
        let target = match rewind {
            "root" => tau_proto::AgentHead::Root,
            "declaration" => declaration,
            _ => aggregate,
        };
        stream_navigate(&mut h, &cid, target);
        if rewind == "declaration" {
            // The background placeholder already closed the provider round.
            assert_eq!(h.selected_head_for_agent(&cid), Some(prefix));
        }
        let before = event_log_events(&h).len();
        for seq in first..frames {
            stream_update(&mut h, "stream-call", seq);
        }
        if success {
            stream_done(&mut h);
        }
        h.handle_disconnect(&crate::test_connection_id("stream-worker"));
        h.retry_pending_agent_publications();
        h.handle_publication_capacity_ready();
        if rewind == "declaration" {
            assert_stream_drained(&h, &cid, frames as usize, success);
            continue;
        }
        assert_eq!(h.selected_head_for_agent(&cid), Some(target));
        assert!(!h.retained_tool_terminal_agents().contains(&cid));
        assert!(
            !h.tool_routing.tool_runtime.pending_terminal_observations["stream-call"]
                .append_rejected
        );
        assert!(!event_log_events(&h)[before..].iter().any(|e| matches!(
            e,
            Event::ToolOutputUpdated(_)
                | Event::ToolBackgroundResult(_)
                | Event::ToolBackgroundError(_)
        )));
        stream_navigate(&mut h, &cid, prefix);
        h.handle_publication_capacity_ready();
        assert_stream_drained(&h, &cid, frames as usize, success);
    }
}

/// A foreground source belongs to the declaring round even when Root is
/// selected. Navigation cannot leave the tree-global dispatch fence armed.
#[test]
fn stream_open_round_closes_off_branch() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
    stream_navigate(&mut h, &cid, tau_proto::AgentHead::Root);
    assert_eq!(
        h.selected_head_for_agent(&cid),
        Some(tau_proto::AgentHead::Root)
    );
    stream_update(&mut h, "stream-call", 0);
    assert_eq!(
        h.selected_head_for_agent(&cid),
        Some(tau_proto::AgentHead::Root)
    );
    stream_done(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    assert_eq!(
        event_log_count(&h, |e| matches!(
            e,
            Event::AgentPromptCreated(_) | Event::AgentInferenceDispatchStarted(_)
        )),
        0
    );
    let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("replay");
    assert_eq!(cold.head(), None);
    for tree in [agent_tree_for_conversation(&h, &cid), &cold] {
        let result = tree
            .terminal_tool_result_node_id(&"stream-call".into())
            .expect("aggregate");
        assert!(!tree.is_ancestor_head(
            tau_proto::AgentHead::Node(result),
            h.selected_head_for_agent(&cid).expect("selection")
        ));
        assert!(!tree.has_open_foreground_tool_round());
        let source = materialized_source_text(tree);
        assert!(source.contains("frame-0") && source.contains("final-source"));
    }
}

/// Capacity loss followed by navigation must not generate repeated failed
/// admissions, block cancellation on a sibling, or require another report.
#[test]
fn stream_rejected_source_sleeps_until_reselection() {
    for partial in [true, false] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        finish_stream_continuation(&mut h, &cid);
        let prefix = h.selected_head_for_agent(&cid).expect("selection");
        if partial {
            reject_next_semantic_admission(&h);
            stream_update(&mut h, "stream-call", 0);
        } else {
            reject_semantic_admissions(&h, 2);
        }
        stream_done(&mut h);
        assert!(h.retained_tool_terminal_agents().contains(&cid));
        let before = event_log_events(&h).len();
        stream_navigate(&mut h, &cid, tau_proto::AgentHead::Root);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("sibling".into()))
            .expect("dispatch sibling");
        let prompt = active_prompt_for(&h, &cid);
        let mut response = provider_text_response(&prompt, agent.clone(), "");
        response.output_items = vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "other".into(),
            name: ToolName::new("blocking"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(Vec::new()),
            raw_arguments_json: None,
            responses_envelope: None,
        })];
        response.stop_reason = tau_proto::ProviderStopReason::ToolCalls;
        h.handle_provider_response_finished(response)
            .expect("sibling tool");
        assert!(agent_tree_for_conversation(&h, &cid).has_open_foreground_tool_round());
        h.handle_cancel_prompt(
            crate::harness::harness_connection_id(),
            &tau_proto::UiCancelPrompt {
                session_id: h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(agent),
                agent_prompt_id: None,
            },
        );
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_cancel
                .is_none()
        );
        assert!(!agent_tree_for_conversation(&h, &cid).has_open_foreground_tool_round());
        h.retry_pending_agent_publications();
        assert!(!h.retained_tool_terminal_agents().contains(&cid));
        assert!(!event_log_events(&h)[before..].iter().any(|e| matches!(e,
            Event::HarnessNotice(n) if n.kind==tau_proto::notice_kind::HARNESS_FAILURE)));
        stream_navigate(&mut h, &cid, prefix);
        assert_stream_drained(&h, &cid, usize::from(partial), true);
    }
}

/// An earlier call's update can advance the cursor during the very same wake.
#[test]
fn stream_background_terminal_retry_follows_other_call() {
    for success in [true, false] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        start_stream_round(
            &mut h,
            &cid,
            vec![("stream-call", "streaming"), ("other", "streaming")],
        );
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        finish_stream_continuation(&mut h, &cid);
        reject_next_semantic_admission(&h);
        stream_update(&mut h, "other", 0);
        reject_semantic_admissions(&h, 2);
        if success {
            stream_done(&mut h);
        } else {
            h.handle_extension_event_inner(
                &crate::test_connection_id("stream-worker"),
                Event::ToolErrorReported(tau_proto::ToolError {
                    call_id: "stream-call".into(),
                    tool_name: ToolName::new("streaming"),
                    tool_type: tau_proto::ToolType::Function,
                    message: "failure".into(),
                    details: None,
                    captured_output: None,
                    presentation: Default::default(),
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                }),
            )
            .expect("error");
        }
        assert!(
            h.tool_routing
                .tool_runtime
                .retained_terminals
                .contains_key("stream-call")
        );
        h.handle_publication_capacity_ready();
        let agent = durable_agent_id_for_conversation(&h, &cid);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("records");
        let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("replay");
        let update = records
            .iter()
            .find(|r| matches!(r.event, Event::ToolOutputUpdated(_)))
            .expect("update");
        let terminal = records
            .iter()
            .find(|r| {
                matches!(
                    r.event,
                    Event::ToolBackgroundResult(_) | Event::ToolBackgroundError(_)
                )
            })
            .expect("terminal");
        assert_eq!(
            h.wait_tool_terminal_observation(&cid, &"stream-call".into()),
            Some(terminal.observation_id)
        );
        for tree in [agent_tree_for_conversation(&h, &cid), &cold] {
            let parent = tree
                .node_for_durable_event_seq(update.seq)
                .expect("materialized");
            assert_eq!(terminal.parent, tau_core::AgentEventParent::Under(parent));
            assert_eq!(tree.head(), tree.node_for_durable_event_seq(terminal.seq));
        }
    }
}

/// Removing the agent retires both pending publication owners. Late capacity
/// or disconnect callbacks must not recover a terminal for the unloaded agent.
#[test]
fn stream_teardown_retires_held_source() {
    for phase in ["full", "dormant", "intercepted"] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
        let _interceptor = connect_test_tool(&mut h, "teardown-interceptor");
        if phase == "intercepted" {
            h.handle_extension_event(
                "teardown-interceptor",
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(
                        tau_proto::EventName::PROVIDER_TOOL_RESULT,
                    )],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("intercept placeholder");
        } else if phase == "full" {
            h.session_runtime
                .persistence_owner
                .as_ref()
                .expect("owner")
                .reject_admissions_after_for_test(1, 1);
        }
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        if phase == "dormant" {
            finish_stream_continuation(&mut h, &cid);
            stream_navigate(&mut h, &cid, tau_proto::AgentHead::Root);
        }
        if phase == "intercepted" {
            assert!(h.runtime_io.publication.pending_intercept.is_some());
            h.handle_disconnect(&crate::test_connection_id("stream-worker"));
        } else {
            stream_update(&mut h, "stream-call", 0);
            stream_done(&mut h);
        }
        h.remove_agent(&cid);
        assert!(h.runtime_io.publication.pending_intercept.is_none());
        h.handle_publication_capacity_ready();
        h.handle_disconnect(&crate::test_connection_id("stream-worker"));
        let runtime = &h.tool_routing.tool_runtime;
        assert!(runtime.output.pending_placeholders.is_empty());
        assert!(runtime.pending_background_completions.is_empty());
        assert!(runtime.pending_terminal_observations.is_empty());
        assert!(runtime.output.lanes.is_empty());
        assert!(runtime.output.residencies.is_empty());
        assert!(!event_log_events(&h).iter().any(|e| matches!(
            e,
            Event::ToolBackgroundResult(_) | Event::ToolBackgroundError(_)
        )));
    }
}

/// Restored manual tools already count as backgrounded when their custom
/// acknowledgment is resubmitted. They have no incremental output lane.
#[test]
fn stream_restored_placeholder_releases_terminal_without_a_lane() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "stream-worker",
        "stream-worker",
        tau_proto::ClientKind::Tool,
    );
    declare_stream_round(
        &mut h,
        &cid,
        vec![scheduled_test_tool_spec(
            "streaming",
            tau_proto::BackgroundSupport::MinForegroundSeconds(60),
        )],
        vec![("stream-call", "streaming")],
    );
    let id = ToolCallId::from("stream-call");
    assert!(h.tool_routing.tool_runtime.output.lanes.is_empty());
    h.tool_routing.tool_runtime.tool_turn.mark_complete(&id);
    h.tool_routing
        .tool_runtime
        .tool_turn
        .restore_backgrounded(cid.clone(), id.clone());
    let ack = CborValue::Text("custom acknowledgment".into());
    let _interceptor = connect_test_tool(&mut h, "ack-interceptor");
    h.handle_extension_event(
        "ack-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_TOOL_RESULT,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept acknowledgment");
    h.publish_internal_background_placeholder(&id, ack.clone());
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "ack-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("approve acknowledgment");
    stream_done(&mut h);
    assert!(
        h.tool_routing
            .tool_runtime
            .output
            .pending_placeholders
            .contains_key(&id)
    );
    h.handle_publication_capacity_ready();
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let outcomes = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderToolResult(result) => {
                assert_eq!(result.result, ack);
                Some("ack")
            }
            Event::ToolBackgroundResult(_) => Some("done"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert_eq!(outcomes, ["ack", "done"]);
    assert!(
        h.tool_routing
            .tool_runtime
            .output
            .pending_placeholders
            .is_empty()
    );
}

/// Reselecting the same physical head does not restore an inference's
/// authority to defer new inputs. A terminal or next update must wait for
/// the already accepted virtual prefix, then drain on response alone.
#[test]
fn stream_navigation_waits_for_deferred_prefix() {
    for frames in [1, 2] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        let parent = h.selected_head_for_agent(&cid).expect("selection");
        stream_update(&mut h, "stream-call", 0);
        stream_navigate(&mut h, &cid, tau_proto::AgentHead::Root);
        stream_navigate(&mut h, &cid, parent);
        let before = event_log_events(&h).len();
        if frames == 2 {
            stream_update(&mut h, "stream-call", 1);
        }
        stream_done(&mut h);
        h.handle_publication_capacity_ready();
        assert_eq!(h.selected_head_for_agent(&cid), Some(parent));
        assert!(!event_log_events(&h)[before..].iter().any(|e| matches!(
            e,
            Event::ToolOutputUpdated(_) | Event::ToolBackgroundResult(_)
        )));
        finish_stream_continuation(&mut h, &cid);
        assert_stream_drained(&h, &cid, frames, true);
    }
}

/// A background update remains independently activating when a later
/// foreground round keeping its context deferred is cancelled.
#[test]
fn deferred_stream_after_foreground_cancel() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
    h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &prompt,
        "block-call",
        "blocking",
        CborValue::Map(Vec::new()),
    ))
    .expect("foreground round");
    stream_update(&mut h, "stream-call", 0);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes[0]
            .node_id
            .is_none()
    );
    let prompts = |h: &Harness| event_log_count(h, |e| matches!(e, Event::AgentPromptCreated(_)));
    let before = prompts(&h);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(durable_agent_id_for_conversation(&h, &cid)),
            agent_prompt_id: None,
        },
    );
    assert_eq!(prompts(&h), before);
    let deadline = h.next_notification_delivery_deadline().expect("deadline");
    h.process_notification_delivery_deadlines_at(deadline);
    assert_eq!(prompts(&h), before + 1);
    h.shutdown().expect("shutdown");
}

/// The retry owns the next dispatch but no longer needs output capacity
/// for a finished stream once its deferred source materializes.
#[test]
fn deferred_stream_releases_capacity_on_provider_failure() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    start_stream_round(&mut h, &cid, vec![("stream-call", "streaming")]);
    h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
    let prompt = active_prompt_for(&h, &cid);
    let reference = h
        .persisted_tool_call_ref(&cid, &"stream-call".into())
        .expect("stream declaration");
    stream_update(&mut h, "stream-call", 0);
    stream_done(&mut h);
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    assert!(tree.tool_output_needs_residency(reference));
    assert_eq!(h.tool_routing.tool_runtime.output.residencies.len(), 1);
    super::provider_retry::fail_transport(&mut h, agent.clone(), &prompt);
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    assert!(tree.pending_inference_retry().is_some());
    assert!(!tree.tool_output_needs_residency(reference));
    assert!(h.tool_routing.tool_runtime.output.residencies.is_empty());
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes[0]
            .node_id
            .is_some()
    );
    h.shutdown().expect("shutdown");
}
