//! Scheduling oracles for noninterrupting UI input.

use super::*;

/// Admit text through the authenticated UI path with explicit activation
/// advice.
fn submit_with_delivery(
    h: &mut Harness,
    id: &tau_proto::AgentId,
    text: &str,
    delivery: tau_proto::UiPromptDelivery,
) {
    h.handle_authenticated_ui_prompt_submitted_at(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: Some(delivery),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: id.clone(),
            text: text.to_owned(),
            literal: true,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
        Instant::now(),
    )
    .expect("admit UI input");
}

/// Queue input without granting permission to interrupt existing work.
pub(super) fn queue(h: &mut Harness, id: &tau_proto::AgentId, text: &str) {
    submit_with_delivery(
        h,
        id,
        text,
        tau_proto::UiPromptDelivery::Policy(tau_proto::UiPromptActivationPolicy::WhenQuiescent),
    );
}

/// An empty immediate submission is an activation command, not prompt content.
pub(super) fn flush(h: &mut Harness, id: &tau_proto::AgentId) {
    submit_with_delivery(
        h,
        id,
        "",
        tau_proto::UiPromptDelivery::Delay(Duration::ZERO),
    );
}

/// Repeated empty submissions with nothing pending must not manufacture a
/// provider request, transcript entry, or independently retained activation.
#[test]
fn empty_submit_without_pending_input_is_noop() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    h.prompt_coordination
        .pending_notices
        .changed_session_agents
        .insert((h.session_runtime.current_session_id.clone(), id.clone()));
    flush(&mut h, &id);
    flush(&mut h, &id);
    assert_eq!(
        event_log_count(&h, |e| matches!(
            e,
            Event::AgentPromptSubmitted(_)
                | Event::AgentPromptSteered(_)
                | Event::AgentPromptCreated(_)
                | Event::AgentActivationQueued(_)
        )),
        0
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    assert!(
        h.prompt_coordination
            .pending_notices
            .changed_session_agents
            .contains(&(h.session_runtime.current_session_id.clone(), id,))
    );
}

/// A canceled background call's passive completion is real admitted content.
/// Manual flushing delivers its existing text once without an empty user
/// prompt.
#[test]
fn empty_submit_flushes_passive_completion_only() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let call_id: ToolCallId = "flush-passive-completion".into();
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(call_id.clone(), cid.clone());
    h.queue_passive_background_completion_prompt(&cid, &call_id);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    let text = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts[0]
        .text
        .clone();
    flush(&mut h, &id);
    flush(&mut h, &id);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    let prompt = read_nth_prompt_created(&h, 0);
    assert!(
        serde_json::to_string(&prompt)
            .expect("prompt")
            .contains(call_id.as_str())
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptSubmitted(p) if p.text == text)
        ),
        1
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
}

/// Explicit activation overrides only admitted pull-only text. Later text keeps
/// its source policy, and repeated flushes cannot ingest the same occurrence
/// twice.
#[test]
fn empty_submit_flushes_pull_only_once_without_changing_future_policy() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_with_delivery(
        &mut h,
        &id,
        "pull-only input",
        tau_proto::UiPromptDelivery::Delay(Duration::MAX),
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    flush(&mut h, &id);
    flush(&mut h, &id);
    let first = read_nth_prompt_created(&h, 0);
    assert!(
        serde_json::to_string(&first)
            .expect("prompt")
            .contains("pull-only input")
    );
    h.handle_provider_response_finished(provider_text_response(
        &first.agent_prompt_id,
        id.clone(),
        "done",
    ))
    .expect("finish");
    submit_with_delivery(
        &mut h,
        &id,
        "future pull-only",
        tau_proto::UiPromptDelivery::Delay(Duration::MAX),
    );
    h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(60));
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e,
        Event::AgentPromptSubmitted(p) if p.text.is_empty())),
        0
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e,
        Event::AgentPromptSteered(p) if p.text.is_empty())),
        0
    );
}

/// An idle queue starts work, but a second queue cannot interrupt inference.
/// Its text joins a native tool continuation exactly once, without a new turn.
#[test]
fn queue_prompt_idle_and_inference_continuation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    queue(&mut h, &id, "first queued input");
    let first = read_nth_prompt_created(&h, 0);
    queue(&mut h, &id, "queued during inference");
    targeted_cancel::reject_stale(&mut h, &cid, test_agent_prompt_id("previous"));
    flush(&mut h, &id);
    flush(&mut h, &id);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptTerminated(_))),
        0
    );
    h.handle_provider_response_finished(provider_tool_response(
        &first,
        "queue-tool",
        "unregistered_queue_tool",
        CborValue::Map(Vec::new()),
    ))
    .expect("native continuation");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e,
        Event::AgentPromptSteered(p) if p.text == "queued during inference")),
        1
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    let second = read_nth_prompt_created(&h, 1);
    assert!(
        serde_json::to_string(&second)
            .expect("prompt")
            .contains("queued during inference")
    );
    h.handle_provider_response_finished(provider_text_response(
        &second.agent_prompt_id,
        id,
        "done",
    ))
    .expect("finish");
    h.process_notification_delivery_deadlines_at(Instant::now());
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
}

/// Manual compaction at a tool boundary must resume the committed continuation
/// and ingest input queued while the compact provider is running.
#[test]
fn queue_prompt_during_manual_compaction_resumes_tool_continuation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    connect_ready_configured_extension(
        &mut h,
        "work-tool",
        "work-tool",
        tau_proto::ClientKind::Tool,
    );
    let tool = crate::test_connection_id("work-tool");
    h.tool_routing
        .registry
        .register(&tool, shared_test_tool_spec("do_work"));

    queue(&mut h, &id, "start work");
    let first = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &first,
        "work",
        "do_work",
        CborValue::Map(Vec::new()),
    ))
    .expect("start foreground tool");
    // Model two earlier settled rounds so this completion crosses the
    // threshold.
    let status = &mut h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .work_status;
    for _ in 0..2 {
        status.record_substantive_tool_admission();
        assert!(!status.take_working_reminder());
    }
    status.record_substantive_tool_admission();
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        h.session_runtime.current_session_id.clone(),
        Some(id.as_str()),
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1,
        "the open tool round still owns the cut"
    );
    h.handle_extension_event_inner(
        &tool,
        Event::ToolResultReported(final_tool_result("work", "do_work", "finished")),
    )
    .expect("finish foreground tool");
    let compact = read_nth_prompt_created(&h, 1);
    assert_eq!(
        compact.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptSteered(p)
            if p.inference_activation && p.text == STATUS_REMINDER)),
        1,
        "the status reminder has already committed its activation"
    );

    queue(&mut h, &id, "follow up after compaction");
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid compact request"),
    )
    .expect("complete compaction");
    h.process_runtime_deadlines_at(Instant::now());
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentCompacted(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        3,
        "the owed continuation runs without another external input"
    );
    let resumed = read_nth_prompt_created(&h, 2);
    assert_eq!(resumed.operation, tau_proto::PromptOperation::Inference);
    let context = serde_json::to_string(&resumed.context).expect("resumed context");
    let summary = context
        .find("strict fake replacement")
        .expect("replacement appears in resumed context");
    let follow_up: Vec<_> = context
        .match_indices("follow up after compaction")
        .collect();
    assert_eq!(follow_up.len(), 1, "receive queued input exactly once");
    assert!(
        summary < follow_up[0].0,
        "queued input follows the compaction summary"
    );
}

/// A deferred publication behind the last tool result cannot let inference
/// overtake an already accepted UI compaction.
#[test]
fn queued_manual_compaction_precedes_deferred_tool_continuation() {
    check_deferred_tool_continuation(false, true);
    check_deferred_tool_continuation(false, false);
}

/// A navigation committed behind the tool result must not dispatch its
/// continuation on the newly selected branch.
#[test]
fn deferred_tool_continuation_remains_on_its_own_branch() {
    check_deferred_tool_continuation(true, true);
}

fn check_deferred_tool_continuation(rewind: bool, intercept: bool) {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    connect_ready_configured_extension(
        &mut h,
        "work-tool",
        "work-tool",
        tau_proto::ClientKind::Tool,
    );
    let tool = crate::test_connection_id("work-tool");
    h.tool_routing
        .registry
        .register(&tool, shared_test_tool_spec("do_work"));
    if intercept {
        connect_test_tool(&mut h, "tool-interceptor");
        h.handle_extension_event(
            "tool-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(tau_proto::Intercept {
                selectors: vec![tau_proto::EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_TOOL_RESULT,
                )],
                priority: tau_proto::InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");
    }
    queue(&mut h, &id, "start work");
    let first = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &first,
        "work",
        "do_work",
        CborValue::Map(Vec::new()),
    ))
    .expect("start foreground tool");
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        h.session_runtime.current_session_id.clone(),
        Some(id.as_str()),
    );
    h.handle_extension_event_inner(
        &tool,
        Event::ToolResultReported(final_tool_result("work", "do_work", "finished")),
    )
    .expect("report foreground tool result");
    if intercept {
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        assert_eq!(tool_result_count(&h, "work"), 0);
        let deferred_before = h.runtime_io.publication.deferred.len();
        if rewind {
            h.publish_for_agent(
                &cid,
                Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                    agent_id: id.clone(),
                    head: tau_proto::AgentHead::Root,
                }),
            );
        } else {
            h.emit_info("unrelated deferred publication");
        }
        assert_eq!(h.runtime_io.publication.deferred.len(), deferred_before + 1);
        h.handle_extension_event(
            "tool-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(tau_proto::InterceptReply {
                action: tau_proto::InterceptAction::Pass(None),
            })),
        )
        .expect("pass foreground tool result");
    }
    let events = event_log_events(&h);
    let result = events
        .iter()
        .position(|event| matches!(event, Event::ProviderToolResult(result) if result.call_id.as_str() == "work"))
        .expect("canonical tool result");
    let starts: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(i, event)| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some((i, started)),
            _ => None,
        })
        .collect();
    if rewind {
        assert_eq!(
            h.selected_head_for_agent(&cid),
            Some(tau_proto::AgentHead::Root)
        );
        assert!(starts.is_empty(), "the closed tool round is off branch");
        assert_eq!(
            event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
            1
        );
        return;
    }
    assert!(matches!(starts.as_slice(), [(i, started)]
        if *i > result
            && matches!(started.trigger, tau_proto::StandaloneCompactionTrigger::ManualUi { .. })
            && started.resume_through.is_some()));
    let compact = read_nth_prompt_created(&h, 1);
    assert_eq!(
        compact.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2,
        "no ordinary successor while compaction owns the boundary"
    );
    let started = starts[0].1;
    assert_eq!(started.model, first.model);
    assert_eq!(Some(started.cut), started.resume_through);
    assert_eq!(Some(started.cut), h.selected_head_for_agent(&cid));
    queue(&mut h, &id, "input during manual compaction");
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid compact request"),
    )
    .expect("complete compaction");
    h.process_runtime_deadlines_at(Instant::now());
    assert_eq!(
        read_nth_prompt_created(&h, 2).operation,
        tau_proto::PromptOperation::Inference
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        3
    );
    let events = event_log_events(&h);
    let checkpoints: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::AgentInferenceDispatchStarted(checkpoint) => Some(checkpoint),
            _ => None,
        })
        .collect();
    let [initial, successor] = checkpoints.as_slice() else {
        panic!("expected two checkpoints: {checkpoints:?}")
    };
    assert_eq!(initial.model, successor.model);
    assert_eq!(
        successor.transaction_id.as_ref(),
        Some(&started.transaction_id)
    );
    let turns: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::AgentPromptStarted(prompt)
                if prompt.agent_prompt_id == initial.agent_prompt_id
                    || prompt.agent_prompt_id == successor.agent_prompt_id =>
            {
                Some(prompt.outer_turn_id.as_ref())
            }
            _ => None,
        })
        .collect();
    assert!(matches!(turns.as_slice(), [Some(first),Some(next)] if first == next));
    assert_eq!(
        event_log_count(
            &h,
            |event| matches!(event, Event::AgentPromptSteered(steer) if steer.text == "input during manual compaction")
        ),
        1
    );
}

/// Both queue/register orders wake a sole input-only wait once. A foreground
/// sibling prevents the exception, even when input arrived before registration.
#[test]
fn queue_prompt_input_wait_orders_and_siblings() {
    for queued_first in [false, true] {
        for sibling in [false, true] {
            let td = TempDir::new().expect("tempdir");
            let mut h = quiet_provider_harness(td.path()).expect("harness");
            let cid = ensure_test_user_agent(&mut h);
            let id = durable_agent_id_for_conversation(&h, &cid);
            let call = wait_input_call("queue-input-wait");
            let mut remaining = vec![call.id.clone()];
            if sibling {
                remaining.push("queue-sibling".into());
            }
            seed_tools_running(&mut h, &cid, remaining);
            if queued_first {
                queue(&mut h, &id, "queued wait input");
            }
            h.handle_wait_tool_call(&cid, &call, ToolName::new("wait"))
                .expect("wait");
            if !queued_first {
                queue(&mut h, &id, "queued wait input");
            }
            h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(60));
            assert_eq!(
                tool_result_count(&h, call.id.as_str()),
                usize::from(!sibling),
                "queued_first={queued_first}, sibling={sibling}"
            );
            if sibling {
                assert!(h.input_wait_pending_for(&cid));
                assert_eq!(h.next_notification_delivery_deadline(), None);
            } else {
                assert!(!h.input_wait_pending_for(&cid));
                assert_eq!(
                    event_log_count(&h, |e| matches!(e,
                    Event::AgentPromptSteered(p) if p.text == "queued wait input")),
                    1
                );
            }
        }
    }
}

/// Install a real background owner and close its independently authorized
/// placeholder continuation before testing independent queued activation.
fn background_owner(h: &mut Harness, cid: &AgentId) {
    let _events = connect_ready_configured_extension(
        h,
        "queued-background-provider",
        "queued-background-provider",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("queued-background-provider"),
        instant_background_test_tool_spec("queued_background_tool"),
    );
    start_background_tool_and_finish_placeholder_turn(
        h,
        cid,
        "queued-background",
        "queued_background_tool",
    );
}

/// Running background work blocks idle queue activation and all wait modes,
/// including input-only waits. Explicit submit overrides that condition without
/// waiting for the default exact-wait five-second grace.
#[test]
fn queue_prompt_background_waits_require_explicit_submit() {
    for submit_text in ["immediate input", ""] {
        for mode in ["idle", "input", "bare", "exact", "plural"] {
            for queued_first in [false, true] {
                let td = TempDir::new().expect("tempdir");
                let mut h = quiet_provider_harness(td.path()).expect("harness");
                let cid = ensure_test_user_agent(&mut h);
                let id = durable_agent_id_for_conversation(&h, &cid);
                background_owner(&mut h, &cid);
                let before = event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_)));
                let mut call = wait_input_call("queue-background-wait");
                call.arguments = match mode {
                    "bare" => CborValue::Map(Vec::new()),
                    "exact" => CborValue::Map(vec![(
                        CborValue::Text("tool_call_id".into()),
                        CborValue::Text("queued-background".into()),
                    )]),
                    "plural" => CborValue::Map(vec![(
                        CborValue::Text("tool_call_ids".into()),
                        CborValue::Array(vec![CborValue::Text("queued-background".into())]),
                    )]),
                    _ => call.arguments,
                };
                if mode != "idle" {
                    seed_tools_running(&mut h, &cid, vec![call.id.clone()]);
                }
                if queued_first {
                    queue(&mut h, &id, "background queued input");
                }
                if mode != "idle" {
                    h.handle_wait_tool_call(&cid, &call, ToolName::new("wait"))
                        .expect("wait");
                }
                if !queued_first {
                    queue(&mut h, &id, "background queued input");
                }
                h.process_notification_delivery_deadlines_at(
                    Instant::now() + Duration::from_secs(60),
                );
                assert_eq!(tool_result_count(&h, call.id.as_str()), 0, "{mode}");
                assert_eq!(
                    event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
                    before,
                    "{mode}"
                );
                assert_eq!(h.next_notification_delivery_deadline(), None, "{mode}");
                submit_with_delivery(
                    &mut h,
                    &id,
                    submit_text,
                    tau_proto::UiPromptDelivery::Delay(Duration::ZERO),
                );
                if mode != "idle" {
                    assert_eq!(tool_result_count(&h, call.id.as_str()), 1, "{mode}");
                }
                assert_eq!(
                    event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
                    before + 1,
                    "{mode}"
                );
                assert!(h.wait_call_is_backgrounded_for_test(&"queued-background".into()));
                assert!(
                    h.agent_runtime.agent_registry.agents[&cid]
                        .dispatch
                        .pending_prompts
                        .is_empty()
                );
            }
        }
    }
}

/// Queued input remains visible to an independently authorized continuation
/// while an unrelated background call is still running.
#[test]
fn queue_prompt_steers_with_unrelated_background_work() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    background_owner(&mut h, &cid);
    let before = event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_)));
    submit_with_delivery(
        &mut h,
        &id,
        "start independent work",
        tau_proto::UiPromptDelivery::Delay(Duration::ZERO),
    );
    let first = read_nth_prompt_created(&h, before);
    queue(&mut h, &id, "safe background steering");
    h.handle_provider_response_finished(provider_tool_response(
        &first,
        "queue-steering-tool",
        "unregistered_queue_tool",
        CborValue::Map(Vec::new()),
    ))
    .expect("continuation");
    assert_eq!(
        event_log_count(&h, |e| matches!(e,
        Event::AgentPromptSteered(p) if p.text == "safe background steering")),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        before + 2
    );
    assert!(h.wait_call_is_backgrounded_for_test(&"queued-background".into()));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
}

/// An eligible idle hint cannot become permission to interrupt later work.
/// The pending prompt must still wake an input wait once its last sibling
/// commits a terminal, without another input submission or a polling timer.
#[test]
fn queue_prompt_rechecks_idle_hint_and_last_background_terminal() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    background_owner(&mut h, &cid);
    let before = event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_)));
    let call = wait_input_call("queue-terminal-wait");
    seed_tools_running(&mut h, &cid, vec![call.id.clone()]);
    h.handle_wait_tool_call(&cid, &call, ToolName::new("wait"))
        .expect("input wait");
    queue(&mut h, &id, "retained queued input");
    // Model an earlier idle scheduling hint that was followed by owned work
    // before publication could dispatch this occurrence.
    let schedule = h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .pending_prompts
        .back_mut()
        .expect("prompt")
        .delivery_schedule
        .as_mut()
        .expect("schedule");
    schedule.mark_ready_at(DeliveryDeadlineKind::QuiescentIdle, Instant::now());
    assert!(schedule.take_ready_activation(DeliveryDeadlineKind::QuiescentIdle));
    h.process_runtime_deadlines_at(Instant::now());
    assert_eq!(tool_result_count(&h, call.id.as_str()), 0);
    assert_eq!(h.next_notification_delivery_deadline(), None);
    connect_test_tool(&mut h, "queue-terminal-interceptor");
    h.handle_extension_event(
        "queue-terminal-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::TOOL_BACKGROUND_RESULT,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept canonical terminal");
    h.handle_extension_event_inner(
        &crate::test_connection_id("queued-background-provider"),
        Event::ToolResultReported(final_tool_result(
            "queued-background",
            "queued_background_tool",
            "finished",
        )),
    )
    .expect("background terminal");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "queue-terminal-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release canonical terminal");
    assert!(
        h.tool_routing
            .tool_runtime
            .retained_terminals
            .contains_key("queued-background")
    );
    h.process_runtime_deadlines_at(Instant::now());
    assert_eq!(tool_result_count(&h, call.id.as_str()), 0);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        before
    );
    h.retry_retained_tool_terminals(&cid);
    h.process_runtime_deadlines_at(Instant::now());
    assert_eq!(tool_result_count(&h, call.id.as_str()), 1);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        before + 1
    );
    assert!(h.tool_routing.tool_runtime.retained_terminals.is_empty());
}

/// Queued input cannot seal a provisional tool round to manufacture a safe cut;
/// ordinary committed results still pull it into their native continuation.
#[test]
fn queue_prompt_preserves_provisional_round_ownership() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    super::provisional_delivery::start_round(
        &mut h,
        &cid,
        &[tau_proto::BackgroundSupport::MinForegroundSeconds(2)],
    );
    queue(&mut h, &id, "queued provisional input");
    h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(60));
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e,
        Event::ProviderToolResult(r) if r.kind == tau_proto::ToolResultKind::BackgroundPlaceholder)),
        0
    );
    super::provisional_delivery::finish(&mut h, 0);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e,
        Event::AgentPromptSteered(p) if p.text == "queued provisional input")),
        1
    );
}

/// Explicit user cancellation clears queued input rather than retaining a
/// separate wake that could restart the canceled agent.
#[test]
fn queue_prompt_cancel_does_not_restart() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    queue(&mut h, &id, "start");
    queue(&mut h, &id, "cancel this queued input");
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(id),
            agent_prompt_id: None,
        },
    );
    h.process_runtime_deadlines_at(Instant::now() + Duration::from_secs(60));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
}

/// Consuming a queued prompt does not leave a second replay activation after
/// the canonical inference and outer-turn terminal have committed.
#[test]
fn queue_prompt_consumed_input_does_not_reactivate_on_restart() {
    let td = TempDir::new().expect("tempdir");
    {
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let id = durable_agent_id_for_conversation(&h, &cid);
        submit_with_delivery(
            &mut h,
            &id,
            "consume before restart",
            tau_proto::UiPromptDelivery::Delay(Duration::MAX),
        );
        flush(&mut h, &id);
        let prompt = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(provider_text_response(
            &prompt.agent_prompt_id,
            id,
            "done",
        ))
        .expect("canonical finish");
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
            1
        );
        h.shutdown().expect("flush");
    }
    let mut restored =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    restored.process_runtime_deadlines_at(Instant::now());
    restored.try_advance_queue();
    assert_eq!(
        event_log_count(&restored, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
}
