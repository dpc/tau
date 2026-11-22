//! Exercise reminders through real tool dispatch, scheduling, and terminal
//! reports.

use tau_proto::BackgroundSupport;

use super::provisional_delivery::{finish, start_round};
use super::*;
use crate::agent::{DeliveryDeadlineKind, PendingPromptSource};

/// Select only runtime advisories, excluding independent completion prompts.
fn reminders<'a>(h: &'a Harness, cid: &AgentId) -> Vec<&'a PendingPrompt> {
    h.agent_runtime.agent_registry.agents[cid]
        .dispatch
        .pending_prompts
        .iter()
        .filter(|prompt| matches!(prompt.source, PendingPromptSource::ToolRuntimeReminder(_)))
        .collect()
}

/// Finish the placeholder continuation so the tool outlives an idle agent turn.
fn finish_placeholder_continuation(h: &mut Harness, cid: &AgentId) {
    let prompt = read_nth_prompt_created(h, 0);
    h.handle_provider_response_finished(provider_text_response(
        &prompt.agent_prompt_id,
        durable_agent_id_for_conversation(h, cid),
        "Tool continues in the background.",
    ))
    .expect("finish continuation");
}

/// All five thresholds are dispatch-relative, inclusive, one-shot, and retain
/// their full delivery delay even when the scheduler processes them late.
#[test]
fn tool_runtime_reminder_thresholds_and_deadlines_are_dispatch_relative() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    start_round(&mut h, &cid, &[BackgroundSupport::Never]);
    let started = h.next_tool_runtime_reminder_deadline().expect("armed") - Duration::from_secs(60);
    for (index, seconds) in [60, 600, 1800, 7200, 43200].into_iter().enumerate() {
        let due = started + Duration::from_secs(seconds);
        h.process_tool_runtime_reminders_at(due - Duration::from_nanos(1));
        assert_eq!(reminders(&h, &cid).len(), index);
        h.process_tool_runtime_reminders_at(due);
        h.process_tool_runtime_reminders_at(due);
        let notices = reminders(&h, &cid);
        assert_eq!(notices.len(), index + 1);
        let schedule = notices[index].delivery_schedule.as_ref().expect("schedule");
        for kind in [
            DeliveryDeadlineKind::Idle,
            DeliveryDeadlineKind::WaitAny,
            DeliveryDeadlineKind::WaitTool,
        ] {
            assert_eq!(
                schedule.deadline(kind),
                Some(due + Duration::from_secs(seconds))
            );
        }
        assert!(notices[index].text.contains("tool_call_id=\"call0\""));
        assert!(notices[index].text.contains("tool=\"work0\""));
    }
    assert!(h.next_tool_runtime_reminder_deadline().is_none());
    h.process_tool_runtime_reminders_at(started + Duration::from_secs(100_000));
    assert_eq!(reminders(&h, &cid).len(), 5);
}

/// A notice can ride an independent turn before its deadline, and remains
/// ordinary transcript history after the associated tool subsequently ends.
#[test]
fn tool_runtime_reminder_piggybacks_before_its_deadline() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    start_round(&mut h, &cid, &[BackgroundSupport::MinForegroundSeconds(1)]);
    let due = h.next_tool_runtime_reminder_deadline().expect("armed");
    h.process_background_deadlines_at(due);
    finish_placeholder_continuation(&mut h, &cid);
    h.process_tool_runtime_reminders_at(due);
    let before = event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_)));
    h.publish_agent_delivery_with_advice(
        &cid,
        durable_agent_id_for_conversation(&h, &cid).to_string(),
        "independent input".into(),
        tau_proto::AgentMessageKind::Message,
        Some(Duration::ZERO),
    )
    .expect("input");
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, before)).expect("prompt");
    assert!(prompt.contains("Tool has been running for more than 1m."));
    assert!(reminders(&h, &cid).is_empty());
    finish(&mut h, 0);
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, before)).expect("prompt");
    assert!(prompt.contains("Tool has been running for more than 1m."));
}

/// The ordinary runtime timer materializes a reminder at one minute but does
/// not activate an otherwise idle owner until its two-minute deadline.
#[test]
fn tool_runtime_reminder_deadline_activates_without_other_input() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    start_round(&mut h, &cid, &[BackgroundSupport::MinForegroundSeconds(1)]);
    let due = h.next_tool_runtime_reminder_deadline().expect("armed");
    h.process_background_deadlines_at(due);
    finish_placeholder_continuation(&mut h, &cid);
    h.process_runtime_deadlines_at(due);
    let before = event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_)));
    assert_eq!(reminders(&h, &cid).len(), 1);
    h.process_runtime_deadlines_at(due + Duration::from_secs(60) - Duration::from_nanos(1));
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        before
    );
    h.process_runtime_deadlines_at(due + Duration::from_secs(60));
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        before + 1
    );
    assert!(reminders(&h, &cid).is_empty());
}

/// A foreground input wait stays asleep through the two-minute self-wake cut
/// but still settles and steers ordinary user input into its continuation.
#[test]
fn wait_stays_quiet_until_user_input() {
    const CALL_ID: &str = "wait-for-user";
    const USER_TEXT: &str = "real user input";
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("enter wait".to_owned()))
        .expect("dispatch setup");
    let setup = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_input_wait_response(&setup, CALL_ID, 10))
        .expect("dispatch input wait");
    assert!(h.input_wait_pending_for(&cid));
    let timeout = h.next_input_wait_deadline().expect("input timeout");
    let registered_at = timeout - Duration::from_secs(600);
    // Dispatch armed the old reminder just before waiter registration.
    h.process_runtime_deadlines_at(registered_at + Duration::from_secs(60));
    h.process_runtime_deadlines_at(registered_at + Duration::from_secs(120));
    assert!(h.input_wait_pending_for(&cid), "wait woke itself");
    assert_eq!(tool_result_count(&h, CALL_ID), 0);
    assert!(reminders(&h, &cid).is_empty());
    assert!(h.next_tool_runtime_reminder_deadline().is_none());
    assert_eq!(h.next_input_wait_deadline(), Some(timeout));

    h.submit_prompt_to_agent(
        h.session_runtime.current_session_id.clone(),
        agent_id.as_str(),
        PendingPrompt::human_ui(USER_TEXT.to_owned()),
    )
    .expect("admit user input");
    h.process_runtime_deadlines_at(registered_at + Duration::from_secs(121));
    assert!(!h.input_wait_pending_for(&cid));
    assert_eq!(tool_result_count(&h, CALL_ID), 1);
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSteered(prompt) if prompt.text == USER_TEXT
    )));
}

/// Success, error, and cancellation retract queued notices and future timers,
/// including when the report arrives exactly at a reminder delivery deadline.
#[test]
fn tool_runtime_reminders_retract_on_every_terminal_outcome() {
    for outcome in 0..3 {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        start_round(&mut h, &cid, &[BackgroundSupport::Never]);
        let due = h.next_tool_runtime_reminder_deadline().expect("armed");
        h.process_tool_runtime_reminders_at(due);
        assert_eq!(reminders(&h, &cid).len(), 1);
        let event = match outcome {
            0 => Event::ToolResultReported(final_tool_result("call0", "work0", "done")),
            1 => Event::ToolErrorReported(tool_error("call0", "work0", "failed")),
            _ => Event::ToolCancelledReported(tau_proto::ToolCancelled {
                call_id: "call0".into(),
                tool_name: ToolName::new("work0"),
                tool_type: tau_proto::ToolType::Function,
                output: None,
                captured_output: None,
                presentation: Default::default(),
                display: None,
            }),
        };
        h.handle_extension_event_inner(&crate::test_connection_id("provisional-worker"), event)
            .expect("terminal");
        h.process_runtime_deadlines_at(due + Duration::from_secs(60));
        assert!(reminders(&h, &cid).is_empty());
        assert!(h.next_tool_runtime_reminder_deadline().is_none());
        assert!(
            !serde_json::to_string(&read_nth_prompt_created(&h, 0))
                .expect("prompt")
                .contains("Tool has been running")
        );
    }
}

/// A fast call leaves no future work, and reusing its display ID starts a fresh
/// clock rather than inheriting an old threshold or queued notice.
#[test]
fn tool_runtime_reminder_fast_completion_and_call_id_reuse() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    start_round(&mut h, &cid, &[BackgroundSupport::Never]);
    let old_due = h.next_tool_runtime_reminder_deadline().expect("armed");
    finish(&mut h, 0);
    assert!(h.next_tool_runtime_reminder_deadline().is_none());
    h.process_tool_runtime_reminders_at(old_due);
    assert!(reminders(&h, &cid).is_empty());
    // Runtime registration is also the display-ID generation reset boundary.
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert("call0".into(), cid.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        "call0".into(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("new_tool"),
            internal_name: ToolName::new("new_tool"),
            tool_type: tau_proto::ToolType::Function,
            allows_provider_image: false,
            image_storage: Default::default(),
        },
    );
    h.start_tool_runtime_reminders(&"call0".into(), old_due);
    h.process_tool_runtime_reminders_at(old_due);
    assert!(reminders(&h, &cid).is_empty());
    h.process_tool_runtime_reminders_at(old_due + Duration::from_secs(60));
    assert_eq!(reminders(&h, &cid).len(), 1);
    assert!(reminders(&h, &cid)[0].text.contains("new_tool"));
    h.start_tool_runtime_reminders(&"call0".into(), old_due + Duration::from_secs(120));
    assert!(reminders(&h, &cid).is_empty());
}

/// Cold resume keeps delivered advisory history but never revives monotonic
/// timers or a still-undelivered notice from a terminated process.
#[test]
fn tool_runtime_reminder_cold_resume_keeps_only_delivered_history() {
    let td = TempDir::new().expect("temp");
    let state = td.path().join("state");
    let agent_id;
    {
        let mut h = quiet_provider_harness(&state).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        agent_id = durable_agent_id_for_conversation(&h, &cid);
        start_round(&mut h, &cid, &[BackgroundSupport::MinForegroundSeconds(1)]);
        let due = h.next_tool_runtime_reminder_deadline().expect("armed");
        h.process_background_deadlines_at(due);
        finish_placeholder_continuation(&mut h, &cid);
        h.process_runtime_deadlines_at(due + Duration::from_secs(60));
        assert!(reminders(&h, &cid).is_empty());
        h.process_tool_runtime_reminders_at(due + Duration::from_secs(540));
        assert_eq!(reminders(&h, &cid).len(), 1);
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");
    let h = echo_harness_with_start_reason("s1", &state, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    assert!(h.next_tool_runtime_reminder_deadline().is_none());
    let cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(&agent_id)
        .expect("restored agent");
    assert!(reminders(&h, cid).is_empty());
    let history = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("history");
    let text = serde_json::to_string(&history).expect("history JSON");
    assert!(text.contains("Tool has been running for more than 1m."));
    assert!(!text.contains("Tool has been running for more than 10m."));
}

/// Read only committed prompt facts, so interception and retry cannot hide
/// stale context behind a still-running provider request.
fn committed_prompt_text(h: &Harness) -> Vec<String> {
    let mut texts = Vec::new();
    let mut cursor = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(cursor) {
        cursor = entry.seq.next();
        match entry.event {
            Event::AgentPromptSubmitted(prompt) => texts.push(prompt.text),
            Event::AgentPromptSteered(prompt) => texts.push(prompt.text),
            _ => {}
        }
    }
    texts
}

/// Hold either Submitted or Steered delivery, terminate the tool while that
/// publication is parked, then release it. Only the stale reminder disappears;
/// an unrelated queued prompt and the canonical terminal each survive once.
#[test]
fn tool_runtime_reminder_rechecks_liveness_after_interception() {
    for submitted in [false, true] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        start_round(&mut h, &cid, &[BackgroundSupport::MinForegroundSeconds(1)]);
        let due = h.next_tool_runtime_reminder_deadline().expect("armed");
        h.process_background_deadlines_at(due);
        if submitted {
            finish_placeholder_continuation(&mut h, &cid);
        }
        h.process_tool_runtime_reminders_at(due);
        connect_test_tool(&mut h, "reminder-interceptor");
        h.handle_extension_event(
            "reminder-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(if submitted {
                    tau_proto::EventName::AGENT_PROMPT_SUBMITTED
                } else {
                    tau_proto::EventName::AGENT_PROMPT_STEERED
                })],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept reminder");
        if submitted {
            h.process_notification_delivery_deadlines_at(due + Duration::from_secs(60));
        } else {
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("owner")
                .dispatch
                .pending_prompts
                .push_back(PendingPrompt::internal("unrelated input".into()));
            h.fold_pending_prompts_as_steered(&cid);
        }
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        // Harness classification can occur while the ordered publication lane
        // is held; an external report cannot overtake that interception
        // barrier.
        h.publish_harness_owned_terminal_tool_error(
            Some(&cid),
            None,
            tool_error("call0", "work0", "producer disconnected"),
        );
        assert!(h.next_tool_runtime_reminder_deadline().is_none());
        while h.runtime_io.publication.pending_intercept.is_some() {
            h.handle_extension_event(
                "reminder-interceptor",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(None),
                })),
            )
            .expect("release publication");
        }
        let texts = committed_prompt_text(&h);
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("Tool has been running"))
        );
        if !submitted {
            assert_eq!(
                texts
                    .iter()
                    .filter(|text| text.as_str() == "unrelated input")
                    .count(),
                1
            );
        }
        assert_eq!(
            event_log_count(&h, |event| matches!(event,
                Event::ToolBackgroundError(error) if error.call_id == "call0"
            )),
            1
        );
        assert!(
            !h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(&cid)
        );
    }
}

/// A rejected steer retains its exact approved payload. Retrying after a
/// committed terminal must skip that stale member while preserving its suffix.
#[test]
fn tool_runtime_reminder_rechecks_liveness_on_approved_retry() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    start_round(&mut h, &cid, &[BackgroundSupport::MinForegroundSeconds(1)]);
    let due = h.next_tool_runtime_reminder_deadline().expect("armed");
    h.process_background_deadlines_at(due);
    h.process_tool_runtime_reminders_at(due);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("owner")
        .dispatch
        .pending_prompts
        .push_back(PendingPrompt::internal("retained suffix".into()));
    reject_next_semantic_admission(&h);
    h.fold_pending_prompts_as_steered(&cid);
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    finish(&mut h, 0);
    h.retry_pending_agent_publish_completion(&cid);
    let texts = committed_prompt_text(&h);
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("Tool has been running"))
    );
    assert_eq!(
        texts
            .iter()
            .filter(|text| text.as_str() == "retained suffix")
            .count(),
        1
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event,
            Event::ToolBackgroundResult(result) if result.call_id == "call0"
        )),
        1
    );
}
