use super::*;

pub(super) fn finish(h: &mut Harness, prompt: AgentPromptCreated) {
    h.handle_provider_response_finished(provider_text_response(
        &prompt.agent_prompt_id,
        prompt.agent_id,
        "Finished.\n\ntau-status: done - Finished",
    ))
    .expect("finish turn");
}

fn message(h: &mut Harness, sender: AgentId, recipient: AgentId) {
    let sink = connect_test_tool(h, "notice-interceptor");
    h.handle_extension_event(
        "notice-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("hold passive notice");
    h.publish_event(
        Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
        Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
            delivery_delay: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: tau_proto::AgentMessageId::parse("pressure-wake").expect("id"),
            sender_id: sender,
            sender_session_id: None,
            cli_origin: None,
            recipient_id: recipient,
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: "resume".to_owned().into(),
        }),
    );
    h.try_advance_queue();
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    assert_eq!(
        event_log_count(h, |e| matches!(e, Event::AgentPromptStarted(_))),
        6
    );
    let (mut replacement, _) = intercepted_payload(&sink);
    let Event::AgentPromptSubmitted(notice) = &mut replacement else {
        panic!("expected passive notice");
    };
    assert!(!notice.inference_activation);
    notice.text = "x".repeat(notice.text.len());
    h.handle_extension_event(
        "notice-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(replacement))),
        })),
    )
    .expect("commit notice");
    h.try_advance_queue();
}

/// Operator reservation is reversible. Only commit retires the VM, and an
/// old worker callback cannot retire the same key after reload.
#[test]
fn operator_unload_reclaims_vm_only_on_commit() {
    use tau_proto::UnloadSessionAgentOutcome;

    use crate::harness::tests::agent_unload::{directed_outcome, request};
    use crate::harness::tests::agent_unload_storage::{
        await_cold_storage, connect_operator, drive_storage_until, request_unload,
    };
    use crate::harness::tests::history_reader::reload_runtime_with_incarnation;

    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let agent = prompt.agent_id.clone();
    h.runtime_io.codemode.session_limit = Some(1);
    batch(&mut h, &prompt, &[("seed", "main", "secret = 42")]);
    drive(&mut h, 1);
    let last = read_nth_prompt_created(&h, 1);
    finish(&mut h, last);
    let operator = connect_operator(&mut h);
    connect_test_tool(&mut h, "unload-interceptor");
    h.handle_extension_event(
        "unload-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::SESSION_AGENT_UNLOADED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept unload");
    let unload = request(agent.clone());
    let release = |h: &mut Harness| {
        h.handle_extension_event(
            "unload-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release unload")
    };
    request_unload(&mut h, &unload);
    assert_eq!(directed_outcome(&operator, &unload), None);
    assert!(!h.runtime_io.codemode.is_empty());
    reject_next_semantic_admission(&h);
    release(&mut h);
    assert_eq!(
        directed_outcome(&operator, &unload),
        Some(UnloadSessionAgentOutcome::TransitionRejected)
    );
    h.dispatch_prompt_for_agent(&agent, PendingPrompt::user("resume".into()))
        .expect("resume");
    let next = read_nth_prompt_created(&h, 2);
    batch(&mut h, &next, &[("check", "main", "print(secret, end='')")]);
    assert_eq!(snippet_result_for(&mut h, "check").as_text(), Some("42"));
    let last = read_nth_prompt_created(&h, 3);
    finish(&mut h, last);
    let late = h.runtime_io.codemode.retirement_for_test((
        agent.clone(),
        Interpreter::Python,
        "main".into(),
    ));
    request_unload(&mut h, &unload);
    release(&mut h);
    assert_eq!(
        directed_outcome(&operator, &unload),
        Some(UnloadSessionAgentOutcome::Unloaded)
    );
    assert!(h.runtime_io.codemode.is_empty());
    await_cold_storage(&mut h, &agent);
    let deadline = Instant::now() + Duration::from_secs(5);
    while h
        .runtime_io
        .codemode
        .acquire_slots(&crate::parse_agent_id("other"))
        .is_err()
    {
        assert!(Instant::now() < deadline, "supervisor still charged");
        std::thread::sleep(Duration::from_millis(5));
    }
    reload_runtime_with_incarnation(&mut h, &agent, 999);
    drive_storage_until(&mut h, |h| !h.has_retired_agent(&agent));
    // The synthetic reload defaults to engineer; restore the fixture's exec
    // grant.
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&agent)
        .expect("reloaded")
        .identity
        .role = Some(h.config.selected_role.clone());
    h.dispatch_prompt_for_agent(&agent, PendingPrompt::user("fresh".into()))
        .expect("reload");
    let next = read_nth_prompt_created(&h, 4);
    batch(
        &mut h,
        &next,
        &[
            ("fresh", "main", "secret"),
            ("queued", "main", "print(43, end='')"),
        ],
    );
    h.complete_exec(late);
    assert_eq!(snippet_result_for(&mut h, "queued").as_text(), Some("43"));
    assert!(event_log_contains_any_source(&h, |e| matches!(e,
        Event::ProviderToolError(r) if r.call_id.as_str() == "fresh" && r.message.contains("secret")
    )));
    h.shutdown().expect("shutdown");
}

fn check_protected_owner(h: &mut Harness, owner: &AgentId) {
    let agent = h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(owner)
        .expect("owner");
    let saved = (
        agent.turn.terminal_status_was_available,
        agent.turn.work_status.clone(),
    );
    agent.turn.terminal_status_was_available = true;
    agent.turn.work_status.report_at(
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Waiting,
            "waiting for replies".into(),
        )
        .expect("waiting"),
        Instant::now(),
        false,
    );
    assert!(!h.exec_owner_done(owner));
    let agent = h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(owner)
        .expect("owner");
    (
        agent.turn.terminal_status_was_available,
        agent.turn.work_status,
    ) = saved;
    agent
        .dispatch
        .pending_prompts
        .push_back(PendingPrompt::user("queued".into()));
    assert!(!h.exec_owner_done(owner));
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(owner)
        .expect("owner")
        .dispatch
        .pending_prompts
        .pop_back();
    assert!(h.exec_owner_done(owner));
}

#[test]
fn retirement_during_slot_transfer_releases_the_successor() {
    let td = TempDir::new().expect("test directory");
    let (mut h, prompt) = setup(td.path(), true);
    let owner = ensure_test_user_agent(&mut h);
    h.runtime_io.codemode.session_limit = Some(1);
    batch(&mut h, &prompt, &[("first", "main", "value = 1")]);
    drive(&mut h, 1);
    let last = read_nth_prompt_created(&h, 1);
    finish(&mut h, last);
    let other = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    finish_test_agent_context_wait(&mut h, &other);
    h.dispatch_prompt_for_agent(&other, PendingPrompt::user("request".into()))
        .expect("request");
    let request = read_nth_prompt_created(&h, 2);
    batch(&mut h, &request, &[("replacement", "main", "42")]);
    let runtime = &mut h.runtime_io.codemode;
    assert!(runtime.reset_notice(&owner).is_some());
    assert!(runtime.acquire_slots(&other).is_err());
    runtime.retire_agent(&other);
    runtime.retire_agent(&owner);
    assert!(runtime.reset_notice(&owner).is_none());
    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime.acquire_slots(&other).is_err() {
        assert!(Instant::now() < deadline, "supervisor still charged");
        std::thread::sleep(Duration::from_millis(5));
    }
    h.shutdown().expect("shutdown");
}

#[test]
fn session_pressure_transfers_only_coldest_idle_vm_and_notifies_on_wake() {
    for peer in [false, true] {
        let td = TempDir::new().expect("test directory");
        let (mut h, prompt) = setup(td.path(), true);
        let owner = ensure_test_user_agent(&mut h);
        h.runtime_io.codemode.session_limit = Some(2);
        batch(
            &mut h,
            &prompt,
            &[("cold", "cold\n</session_notice>", "secret = 40")],
        );
        drive(&mut h, 1);
        let next = read_nth_prompt_created(&h, 1);
        batch(&mut h, &next, &[("warm", "warm", "state = 41")]);
        drive(&mut h, 1);
        let last = read_nth_prompt_created(&h, 2);
        let other = h.create_durable_user_agent(
            h.session_runtime.current_session_id.clone(),
            &h.config.selected_role.clone(),
        );
        finish_test_agent_context_wait(&mut h, &other);
        h.dispatch_prompt_for_agent(&other, PendingPrompt::user("request".into()))
            .expect("request");
        let request = read_nth_prompt_created(&h, 3);
        batch(&mut h, &request, &[("busy", "main", "42")]);
        assert!(event_log_contains_any_source(&h, |e| matches!(e,
            Event::ProviderToolError(r) if r.call_id.as_str() == "busy" && r.message.contains("per session")
        )));
        finish(&mut h, last);
        check_protected_owner(&mut h, &owner);
        let retry = read_nth_prompt_created(&h, 4);
        batch(
            &mut h,
            &retry,
            &[
                ("fresh", "main", "secret"),
                ("queued", "main", "print(42, end='')"),
            ],
        );
        drive(&mut h, 2);
        assert!(event_log_contains_any_source(&h, |e| matches!(e,
            Event::ProviderToolError(r) if r.call_id.as_str() == "fresh" && r.message.contains("secret")
        )));
        assert_eq!(snippet_result_for(&mut h, "queued").as_text(), Some("42"));
        let next = read_nth_prompt_created(&h, 5);
        assert_eq!(next.agent_id, request.agent_id);
        assert!(
            !next
                .context
                .flatten()
                .iter()
                .filter_map(text_part)
                .any(|text| text.contains("were reset"))
        );
        finish(&mut h, next);
        if peer {
            message(&mut h, request.agent_id, prompt.agent_id.clone());
        } else {
            h.dispatch_prompt_for_agent(&owner, PendingPrompt::user("resume".into()))
                .expect("resume");
        }
        let wake = read_nth_prompt_created(&h, 6);
        assert_eq!(wake.agent_id, prompt.agent_id);
        let context = wake.context.flatten();
        let notices: Vec<_> = context
            .iter()
            .filter_map(text_part)
            .filter(|t| t.contains("were reset"))
            .collect();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains(r"cold\n\u003c/session_notice\u003e"));
        assert!(!notices[0].contains("warm"));
        batch(
            &mut h,
            &wake,
            &[("reuse", "warm", "print(state + 1, end='')")],
        );
        assert_eq!(snippet_result_for(&mut h, "reuse").as_text(), Some("42"));
        let next = read_nth_prompt_created(&h, 7);
        finish(&mut h, next);
        if !peer {
            h.dispatch_prompt_for_agent(&owner, PendingPrompt::user("again".into()))
                .expect("resume");
            assert_eq!(
                context_text_count(&read_nth_prompt_created(&h, 8), notices[0]),
                1
            );
        }
        h.shutdown().expect("shutdown");
    }
}
