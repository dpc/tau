//! Native-result versus provisional-placeholder scheduling at real harness
//! cuts.

use std::time::{Duration, Instant};

use tau_proto::{AgentMessageKind, BackgroundSupport, ToolResultKind};

use super::*;

/// Declare and dispatch a real provider round with independently chosen minima.
pub(super) fn start_round(h: &mut Harness, cid: &AgentId, policies: &[BackgroundSupport]) {
    let connection = crate::test_connection_id("provisional-worker");
    connect_ready_configured_extension(
        h,
        "provisional-worker",
        "provisional-worker",
        tau_proto::ClientKind::Tool,
    );
    let specs: Vec<_> = policies
        .iter()
        .enumerate()
        .map(|(i, policy)| scheduled_test_tool_spec(&format!("work{i}"), *policy))
        .collect();
    for spec in &specs {
        h.tool_routing.registry.register(&connection, spec.clone());
    }
    let prompt = test_agent_prompt_id("provisional-round");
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
    response.output_items = policies
        .iter()
        .enumerate()
        .map(|(i, _)| {
            ContextItem::ToolCall(ToolCallItem {
                call_id: format!("call{i}").into(),
                name: ToolName::new(format!("work{i}")),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            })
        })
        .collect();
    response.stop_reason = tau_proto::ProviderStopReason::ToolCalls;
    h.handle_provider_response_finished(response)
        .expect("declare round");
}

/// Complete a producer through the authenticated report path.
pub(super) fn finish(h: &mut Harness, i: usize) {
    h.handle_extension_event_inner(
        &crate::test_connection_id("provisional-worker"),
        Event::ToolResultReported(final_tool_result(
            &format!("call{i}"),
            &format!("work{i}"),
            &format!("real-result-{i}"),
        )),
    )
    .expect("real terminal");
}

/// Count only native placeholder facts, not renderer copies.
fn placeholders(h: &Harness) -> usize {
    event_log_count(h, |event| {
        matches!(event, Event::ProviderToolResult(result)
        if result.kind == ToolResultKind::BackgroundPlaceholder)
    })
}

/// All-real native results continue immediately even when input was already
/// ready before the minimum. No provisional choice becomes durable first.
#[test]
fn real_results_before_sealing_continue_immediately() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let target = durable_agent_id_for_conversation(&h, &cid);
    start_round(
        &mut h,
        &cid,
        &[BackgroundSupport::MinForegroundSeconds(2); 2],
    );
    h.publish_agent_delivery_with_advice(
        &cid,
        target.to_string(),
        "ready input".into(),
        AgentMessageKind::Message,
        Some(Duration::ZERO),
    )
    .expect("input");
    assert_eq!(placeholders(&h), 0);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    finish(&mut h, 0);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    finish(&mut h, 1);
    assert_eq!(placeholders(&h), 0);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert!(h.next_provisional_background_deadline().is_none());
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 0)).expect("prompt");
    for expected in ["ready input", "real-result-0", "real-result-1"] {
        assert!(prompt.contains(expected));
    }
}

/// A completed long-minimum sibling stops delaying the remaining fallback.
/// The mixed real/placeholder aggregate preserves provider declaration order
/// and starts exactly one continuation.
#[test]
fn mixed_real_and_placeholder_round_removes_completed_minimum() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    start_round(
        &mut h,
        &cid,
        &[
            BackgroundSupport::MinForegroundSeconds(2),
            BackgroundSupport::MinForegroundSeconds(20),
        ],
    );
    let fallback = h.provisional_tool_round(&cid).expect("round").fallback_at;
    finish(&mut h, 1);
    assert_eq!(h.next_provisional_background_deadline(), Some(fallback));
    assert_eq!(placeholders(&h), 0);
    h.process_runtime_deadlines_at(fallback);
    assert_eq!(placeholders(&h), 1);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    let results = tree
        .all_entries()
        .find_map(|entry| {
            if let tau_core::AgentEntry::ToolResults { items } = entry {
                Some(items)
            } else {
                None
            }
        })
        .expect("native aggregate")
        .as_slice();
    assert_eq!(
        results
            .iter()
            .map(|item| item.call_id.as_str())
            .collect::<Vec<_>>(),
        ["call0", "call1"]
    );
    assert!(
        results[0]
            .render_provider_text()
            .contains("running-in-background")
    );
    assert!(results[1].render_provider_text().contains("real-result-1"));
}

/// Default-sized and larger explicit minima gate reservation, not execution.
/// The fallback is max(dispatch+15s, minimum), with no extra three-second
/// grace.
#[test]
fn fallback_is_dispatch_anchored_and_honors_longer_minima() {
    for minimum in [0, 2, 15, 20] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let before = Instant::now();
        start_round(
            &mut h,
            &cid,
            &[BackgroundSupport::MinForegroundSeconds(minimum)],
        );
        let after = Instant::now();
        let deadline = h.next_provisional_background_deadline().expect("fallback");
        let delay = Duration::from_secs(minimum.max(15));
        assert!(before + delay <= deadline && deadline <= after + delay);
        h.process_background_deadlines_at(deadline - Duration::from_nanos(1));
        assert_eq!(placeholders(&h), 0);
        h.process_background_deadlines_at(deadline);
        assert_eq!(placeholders(&h), 1);
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1
        );
        h.process_background_deadlines_at(deadline + Duration::from_secs(100));
        assert_eq!(placeholders(&h), 1);
        assert!(h.next_provisional_background_deadline().is_none());
    }
}

/// Finite input advice becomes sticky at its own deadline, then waits only for
/// the remaining minimum. Exercise the actual scheduler rather than invoking
/// the background transition directly.
#[test]
fn central_scheduler_seals_on_future_input_after_all_minima() {
    for delay in [1, 3, 8] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let target = durable_agent_id_for_conversation(&h, &cid);
        start_round(
            &mut h,
            &cid,
            &[
                BackgroundSupport::MinForegroundSeconds(2),
                BackgroundSupport::MinForegroundSeconds(4),
            ],
        );
        let eligible = h.provisional_tool_round(&cid).expect("round").eligible_at;
        h.publish_agent_delivery_with_advice(
            &cid,
            target.to_string(),
            "finite input".into(),
            AgentMessageKind::Message,
            Some(Duration::from_secs(delay)),
        )
        .expect("input");
        let input_deadline = h
            .next_notification_delivery_deadline()
            .expect("input deadline");
        assert_eq!(h.next_runtime_deadline(), Some(input_deadline));
        h.process_runtime_deadlines_at(input_deadline - Duration::from_nanos(1));
        assert_eq!(placeholders(&h), 0);
        h.process_runtime_deadlines_at(input_deadline);
        if input_deadline < eligible {
            assert_eq!(placeholders(&h), 0);
            assert_eq!(h.next_runtime_deadline(), Some(eligible));
            h.process_runtime_deadlines_at(eligible);
        }
        assert_eq!(placeholders(&h), 2);
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1
        );
        assert!(h.next_provisional_background_deadline().is_none());
    }
}

/// An accepted ordinary native terminal owns the lane while interception or
/// persistence is parked. Success, error and cancellation must all remain
/// native and continue once immediately after their publication commits.
#[test]
fn accepted_native_terminals_block_provisional_fallback_through_retry() {
    for outcome in 0..3 {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        start_round(&mut h, &cid, &[BackgroundSupport::MinForegroundSeconds(2)]);
        connect_test_tool(&mut h, "native-interceptor");
        let (selector, terminal) = match outcome {
            0 => (
                tau_proto::EventName::PROVIDER_TOOL_RESULT,
                Event::ToolResultReported(final_tool_result("call0", "work0", "native success")),
            ),
            1 => (
                tau_proto::EventName::PROVIDER_TOOL_ERROR,
                Event::ToolErrorReported(tool_error("call0", "work0", "native error")),
            ),
            _ => (
                tau_proto::EventName::TOOL_CANCELLED,
                Event::ToolCancelledReported(tau_proto::ToolCancelled {
                    call_id: "call0".into(),
                    tool_name: ToolName::new("work0"),
                    tool_type: tau_proto::ToolType::Function,
                    output: Some("native cancel".into()),
                    captured_output: None,
                    presentation: Default::default(),
                    display: None,
                }),
            ),
        };
        h.handle_extension_event(
            "native-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(selector)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("interceptor");
        h.handle_extension_event_inner(&crate::test_connection_id("provisional-worker"), terminal)
            .expect("terminal");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        assert!(h.next_provisional_background_deadline().is_none());
        h.process_runtime_deadlines_at(Instant::now() + Duration::from_secs(120));
        assert_eq!(placeholders(&h), 0);
        reject_next_semantic_admission(&h);
        h.handle_extension_event(
            "native-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release canonical terminal");
        assert!(h.next_provisional_background_deadline().is_none());
        h.process_background_deadlines_at(Instant::now() + Duration::from_secs(120));
        assert_eq!(placeholders(&h), 0);
        h.retry_retained_tool_terminals(&cid);
        assert_eq!(placeholders(&h), 0);
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1
        );
        assert!(!event_log_contains_any_source(&h, |e| matches!(
            e,
            Event::ToolBackgroundResult(_) | Event::ToolBackgroundError(_)
        )));
    }
}

/// An unrelated ready occurrence selects the latest minimum across the round,
/// while passive input does not. Neither readiness nor repeated checks
/// debounce.
#[test]
fn ready_input_seals_at_minimum_and_passive_input_does_not() {
    for delay in [Duration::ZERO, Duration::MAX] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let target = durable_agent_id_for_conversation(&h, &cid);
        start_round(
            &mut h,
            &cid,
            &[
                BackgroundSupport::MinForegroundSeconds(2),
                BackgroundSupport::MinForegroundSeconds(4),
            ],
        );
        let round = h.provisional_tool_round(&cid).expect("provisional");
        h.publish_agent_delivery_with_advice(
            &cid,
            target.to_string(),
            "coalesced input".into(),
            AgentMessageKind::Message,
            Some(delay),
        )
        .expect("input");
        let deadline = h.next_provisional_background_deadline().expect("deadline");
        assert_eq!(
            deadline,
            if delay == Duration::ZERO {
                round.eligible_at
            } else {
                round.fallback_at
            }
        );
        h.process_background_deadlines_at(round.eligible_at - Duration::from_nanos(1));
        assert_eq!(placeholders(&h), 0);
        h.process_background_deadlines_at(round.eligible_at);
        assert_eq!(
            placeholders(&h),
            if delay == Duration::ZERO { 2 } else { 0 }
        );
        h.process_background_deadlines_at(round.fallback_at);
        assert_eq!(placeholders(&h), 2);
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1
        );
    }
}

/// A native-only sibling keeps every provisional result replaceable beyond the
/// fallback; its completion removes the barrier without a spinning timer.
#[test]
fn never_sibling_blocks_provisional_sealing_until_native_completion() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    start_round(
        &mut h,
        &cid,
        &[
            BackgroundSupport::MinForegroundSeconds(2),
            BackgroundSupport::Never,
        ],
    );
    let later = Instant::now() + Duration::from_secs(60);
    assert!(h.next_provisional_background_deadline().is_none());
    h.process_background_deadlines_at(later);
    assert_eq!(placeholders(&h), 0);
    finish(&mut h, 1);
    assert!(h.next_provisional_background_deadline().is_some());
    h.process_background_deadlines_at(later);
    assert_eq!(placeholders(&h), 1);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
}
