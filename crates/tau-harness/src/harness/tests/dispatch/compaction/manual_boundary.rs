//! Manual request ownership across idle failures and delayed publication.

use super::*;

fn setup() -> (TempDir, Harness, AgentId) {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let model = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model");
    model.supports_compaction = false;
    model.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    append_byte_fit_text(&mut h, &cid, "history ".repeat(80));
    (td, h, cid)
}

fn request_ui(h: &mut Harness, cid: &AgentId) {
    let id = durable_agent_id_for_conversation(h, cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(id.as_str()),
    );
}

fn starts(h: &Harness) -> Vec<tau_proto::AgentStandaloneCompactionStarted> {
    event_log_events(h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some(started),
            _ => None,
        })
        .collect()
}

#[test]
fn idle_failure_recovery_resumes_only_owed_inference() {
    for (pending_ui, self_tool) in [(false, false), (true, false), (false, true)] {
        let (_td, mut h, cid) = setup();
        request_ui(&mut h, &cid);
        let compact = read_nth_prompt_created(&h, 0);
        let mut failed =
            provider_text_response(&compact.agent_prompt_id, compact.agent_id, "ignored");
        failed.output_items.clear();
        failed.error = Some("failed".to_owned());
        h.handle_provider_response_finished(failed)
            .expect("idle failure");

        if self_tool {
            // Seed a complete round directly: ordinary dispatch is paused.
            request_seeded_self_compaction(&mut h, &cid, ToolCallId::from("self-recovery"));
        } else {
            if pending_ui {
                h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("queued".to_owned()))
                    .expect("queue input");
            }
            request_ui(&mut h, &cid);
        }
        let starts = starts(&h);
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0].resume_through, None);
        assert_eq!(
            starts[1].supersedes.as_ref(),
            Some(&starts[0].transaction_id)
        );
        let owed = pending_ui || self_tool;
        assert_eq!(
            starts[1].resume_through,
            owed.then(|| h.selected_head_for_agent(&cid).expect("head"))
        );
        let retry = read_nth_prompt_created(&h, 1);
        h.handle_provider_response_finished(provider_text_response(
            &retry.agent_prompt_id,
            retry.agent_id,
            "replacement",
        ))
        .expect("success");
        h.try_advance_queue();
        assert_eq!(
            event_log_count(
                &h,
                |e| matches!(e, Event::AgentPromptCreated(p) if p.operation == tau_proto::PromptOperation::Inference)
            ),
            usize::from(owed)
        );
    }
}

#[test]
fn self_start_rechecks_preserve_intercepted_then_retained_owner() {
    let (_td, mut h, cid) = setup();
    connect_test_tool(&mut h, "park-start");
    h.handle_extension_event(
        "park-start",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_STANDALONE_COMPACTION_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    request_seeded_self_compaction(&mut h, &cid, ToolCallId::from("self-park"));
    let key = h
        .prompt_coordination
        .compaction_runtime
        .accepted_manual_tools
        .keys()
        .next()
        .expect("accepted")
        .clone();
    let Event::AgentStandaloneCompactionStarted(started) = &h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .expect("parked")
        .event
    else {
        panic!("expected start")
    };
    let transaction = started.transaction_id.clone();
    let next = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .next_prompt_index;
    let recheck = |h: &mut Harness| {
        assert!(h.start_accepted_manual_compaction(&cid, &key));
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .next_prompt_index,
            next
        );
        assert!(h.runtime_io.publication.deferred.is_empty());
        assert!(starts(h).is_empty());
    };
    recheck(&mut h);
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "park-start",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("reject append");
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    recheck(&mut h);
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    h.retry_pending_agent_publish_completion(&cid);
    let starts = starts(&h);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].transaction_id, transaction);
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
}
