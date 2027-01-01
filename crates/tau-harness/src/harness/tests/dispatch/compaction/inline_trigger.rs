//! Inline control belongs to one live request, not the history it leaves
//! behind.

use super::super::provider_retry::make_retry_due;
use super::*;

fn request(h: &mut Harness, cid: &AgentId) {
    let id = durable_agent_id_for_conversation(h, cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(id.as_str()),
    );
}

fn assert_trigger(context: &tau_proto::PromptContext, expected: bool) {
    assert_eq!(
        context
            .flatten_iter()
            .filter(|item| matches!(item, ContextItem::CompactionTrigger))
            .count(),
        usize::from(expected)
    );
    if expected {
        assert!(
            matches!(context.blocks.last(), Some(tau_proto::ContextBlock::UserInput(block)) if block.items == [ContextItem::CompactionTrigger])
        );
    }
}

fn finish(h: &mut Harness, prompt: AgentPromptCreated, text: &str) {
    h.handle_provider_response_finished(provider_text_response(
        &prompt.agent_prompt_id,
        prompt.agent_id,
        text,
    ))
    .expect("assistant response");
}

fn switch_to_standalone(h: &mut Harness, cid: &AgentId) {
    let original: tau_proto::ModelId = "test/model".into();
    let alternate: tau_proto::ModelId = "test/alternate".into();
    let mut info = h.provider_runtime.model_info[&original].clone();
    info.id = alternate.clone();
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    h.provider_runtime
        .model_info
        .insert(alternate.clone(), info);
    h.provider_runtime.available_models.push(alternate.clone());
    h.provider_runtime.model_routes.insert(
        alternate.clone(),
        h.provider_runtime.model_routes[&original].clone(),
    );
    h.handle_ui_agent_model_select(
        crate::harness::harness_connection_id(),
        tau_proto::UiAgentModelSelect {
            session_id: test_session_id("s1"),
            target_agent_id: Some(durable_agent_id_for_conversation(h, cid)),
            model: alternate,
        },
    )
    .expect("switch model");
}

#[test]
fn inline_trigger_is_not_history_live_or_after_restart() {
    for restart in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        let cid = ensure_test_user_agent(&mut h);
        append_byte_fit_text(&mut h, &cid, "portable input".into());
        let before = h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .head
            .expect("initial head");
        request(&mut h, &cid);
        let first = read_nth_prompt_created(&h, 0);
        assert_trigger(&first.context, true);
        finish(&mut h, first, "first reply");
        request(&mut h, &cid);
        let second = read_nth_prompt_created(&h, 1);
        assert_trigger(&second.context, true);
        finish(&mut h, second, "second reply");
        if restart {
            h.shutdown().expect("shutdown");
            h = quiet_provider_harness_with_start_reason(
                td.path(),
                tau_proto::SessionStartReason::Resume,
            )
            .expect("restart");
            enable_remote_compaction_for_test_model(&mut h);
        }
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        let tree = h
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("tree");
        let head = h.agent_runtime.agent_registry.agents[&cid].identity.head;
        let trigger = tree
            .active_provider_window(head)
            .transcript
            .into_iter()
            .find_map(|(node, entry)| {
                matches!(entry, AgentEntry::CompactionTrigger { .. }).then_some(node)
            })
            .expect("first trigger");
        for cut in [before, trigger] {
            let (prefix, _) = crate::prompt::assemble_prompt_context_for_provider(
                tree,
                head,
                Some(tau_proto::AgentHead::Node(cut)),
                &tau_proto::ModelId::from("test/model").provider,
                &Default::default(),
            )
            .expect("bounded prefix");
            assert_trigger(&prefix.context, false);
            assert!(
                prefix
                    .context
                    .flatten_iter()
                    .any(|item| text_part(&item).is_some_and(|s| s.contains("portable input")))
            );
        }
        switch_to_standalone(&mut h, &cid);
        let index = if restart { 0 } else { 2 };
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next input".into()))
            .expect("ordinary");
        let next = read_nth_prompt_created(&h, index);
        assert_eq!(next.model, tau_proto::ModelId::from("test/alternate"));
        assert_trigger(&next.context, false);
        let text = serde_json::to_string(&next.context).expect("context");
        let positions = [
            "portable input",
            "first reply",
            "second reply",
            "next input",
        ]
        .map(|part| text.find(part).expect("portable history"));
        assert!(positions.is_sorted());
        finish(&mut h, next, "done");
        request(&mut h, &cid);
        let standalone = read_nth_prompt_created(&h, index + 1);
        assert_eq!(
            standalone.operation,
            tau_proto::PromptOperation::StandaloneCompaction
        );
        assert_trigger(&standalone.context, true);
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn rejected_inline_start_leaves_no_trigger_at_abandoned_head() {
    for restart in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        let cid = ensure_test_user_agent(&mut h);
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("role")
            .inference_compaction = Some(path_tau_config_settings::RoleCompaction::Reserve(1001));
        append_byte_fit_text(&mut h, &cid, "portable input".into());
        h.deliver_discovery_for_activation(&cid);
        request(&mut h, &cid);
        assert!(event_log_contains_any_source(&h, |e| matches!(
            e,
            Event::AgentCompactionTriggered(_)
        )));
        assert!(!event_log_contains_any_source(&h, |e| matches!(
            e,
            Event::AgentPromptCreated(_)
        )));
        if restart {
            h.shutdown().expect("shutdown");
            h = quiet_provider_harness_with_start_reason(
                td.path(),
                tau_proto::SessionStartReason::Resume,
            )
            .expect("restart");
            enable_remote_compaction_for_test_model(&mut h);
        }
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("role")
            .inference_compaction = None;
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        let tree = h
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("agent tree");
        let head = h.agent_runtime.agent_registry.agents[&cid].identity.head;
        assert!(matches!(
            tree.node(head.expect("head")).expect("node").entry,
            AgentEntry::CompactionTrigger { .. }
        ));
        assert_trigger(
            &crate::prompt::assemble_prompt_context_from(tree, head).context,
            false,
        );
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("unrelated".into()))
            .expect("ordinary");
        assert_trigger(&read_nth_prompt_created(&h, 0).context, false);
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn inline_trigger_follows_only_the_retry_successor() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "retry-provider",
        "retry-provider",
        tau_proto::ClientKind::Provider,
    );
    h.provider_runtime.model_routes.insert(
        "test/model".into(),
        crate::test_connection_id("retry-provider"),
    );
    let cid = ensure_test_user_agent(&mut h);
    request(&mut h, &cid);
    let first = read_nth_prompt_created(&h, 0);
    assert_trigger(&first.context, true);
    let source = h.provider_runtime.pending_prompts[&first.agent_prompt_id].clone();
    h.handle_extension_event_inner(
        &source,
        Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
            incomplete_thinking: false,
            dispatch_to_first_semantic_us: None,
            agent_prompt_id: first.agent_prompt_id,
            agent_id: first.agent_id,
            category: tau_proto::ProviderRetryCategory::Transport,
            retry_after_millis: None,
            error: None,
            usage: None,
            backend: None,
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    )
    .expect("retryable failure");
    append_user_message_via_event(&mut h, "s1", "during backoff");
    make_retry_due(&mut h, &cid);
    let retry = read_nth_prompt_created(&h, 1);
    assert_eq!(context_text_count(&retry, "during backoff"), 1);
    assert_trigger(&retry.context, true);
    finish(&mut h, retry, "done");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next input".into()))
        .expect("ordinary");
    assert_trigger(&read_nth_prompt_created(&h, 2).context, false);
    h.shutdown().expect("shutdown");
}

/// Switching back before publication drains cannot revive old inline intent.
#[test]
fn intercepted_inline_trigger_does_not_survive_a_round_trip_model_switch() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let cid = ensure_test_user_agent(&mut h);
    let source = "inline-trigger-interceptor";
    connect_test_tool(&mut h, source);
    h.handle_extension_event(
        source,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_COMPACTION_TRIGGERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept trigger");
    request(&mut h, &cid);
    assert!(!event_log_contains_any_source(&h, |e| matches!(
        e,
        Event::AgentCompactionTriggered(_)
    )));
    switch_to_standalone(&mut h, &cid);
    assert_eq!(
        h.model_for_agent_role(&h.agent_runtime.agent_registry.agents[&cid]),
        Some("test/alternate".into())
    );
    h.handle_ui_agent_model_select(
        crate::harness::harness_connection_id(),
        tau_proto::UiAgentModelSelect {
            session_id: test_session_id("s1"),
            target_agent_id: Some(durable_agent_id_for_conversation(&h, &cid)),
            model: "test/model".into(),
        },
    )
    .expect("switch back");
    h.handle_extension_event(
        source,
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit trigger");
    assert!(event_log_contains_any_source(&h, |e| matches!(
        e,
        Event::AgentCompactionTriggered(_)
    )));
    let prompt = read_nth_prompt_created(&h, 0);
    assert_eq!(prompt.model, tau_proto::ModelId::from("test/model"));
    assert_trigger(&prompt.context, false);
    h.shutdown().expect("shutdown");
}
