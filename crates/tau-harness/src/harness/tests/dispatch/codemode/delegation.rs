use super::*;

fn coordinator(td: &TempDir, ephemeral: bool) -> (Harness, AgentPromptCreated) {
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("configured role")
        .enable_tools
        .extend(
            [
                "exec",
                "agent_list",
                "agent_watch",
                "agent_start",
                "message",
            ]
            .map(ToolName::new),
        );
    h.handle_ui_create_agent_from(
        &crate::test_connection_id("fixture-ui"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "coordinator".to_owned(),
            literal: false,
            session_id: h.session_runtime.current_session_id.clone(),
            role: h.config.selected_role.clone(),
            model_override: None,
            effort_override: None,
            metadata: vec![tau_proto::AgentInitialMetadata {
                key: tau_proto::AgentMetadataKey::new("project"),
                value: CborValue::Text("test".into()),
                inheritable: true,
            }],
            initial_prompt: None,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
            parent_agent: None,
            ephemeral,
        },
    )
    .expect("coordinator");
    let cid = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStarted(s) => Some(s.agent_id),
            _ => None,
        })
        .expect("created coordinator");
    finish_test_agent_context_wait(&mut h, &cid);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("delegate".into()))
        .expect("dispatch coordinator prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    assert_exclusive_tools(&prompt, ["exec", "wait"]);
    (h, prompt)
}

#[test]
fn exclusive_exec_delegates_and_contacts_a_real_child() {
    let td = TempDir::new().expect("state");
    let (mut h, prompt) = coordinator(&td, false);
    assert!(!prompt.system_prompt.contains("agent_start("));
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            r#"
start = tools.agent_start
family = await tools.tool(query="agent")
assert "agent_start(" in family and "Roles: " in family and "engineer" in family, family
assert "agent_list(" in family and "agent_watch(" in family
look = import_tool("functions", "tool")
assert "agent_start(" in (await look(query="agent_start"))
bound = tools.tool
assert (await bound(query="AGENT")) == family
me = [a["agent_id"] for a in (await tools.agent_list())["agents"] if a["self"]][0]
assert isinstance(await tools.agent_watch(agent_id=me, enable=True), ToolError)
failure = await start(role="absent", prompt="ignore")
assert isinstance(failure, ToolError), failure
child = await start(role="engineer", prompt="review")
assert isinstance(child, dict), child
cid = child["sub_agent_id"]
listing = await tools.agent_list(query=cid)
assert listing["agents"][0]["agent_id"] == cid and not listing["truncated"], listing
assert await tools.agent_watch(agent_id=cid, enable=False) == {}
assert isinstance(await tools.agent_watch(agent_id="@" + cid, enable=True), dict)
receipt = await tools.message(recipient_id="@"+cid, message="follow-up")
assert isinstance(receipt, dict), receipt
print("contacted", end='')
"#,
        )],
    );
    let result = snippet_result(&mut h);
    assert_eq!(result.as_text(), Some("contacted"));
    assert!(h.tool_routing.tool_runtime.exec_inner_calls.is_empty());
    let child = only_child(&h, &prompt, false);
    let child_events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(child.as_str())
        .expect("child events");
    assert!(child_events.iter().any(|entry| matches!(
        &entry.event,
        Event::AgentMetadataSet(set)
            if set.key.as_str() == "project" && set.inheritable && set.value.as_text() == Some("test")
    )));
    let watches: Vec<_> = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentWatchesUpdated(update) if update.watcher_id == prompt.agent_id => {
                Some(update.watched_agent_ids)
            }
            _ => None,
        })
        .collect();
    assert_eq!(watches, [vec![child.clone()], vec![], vec![child.clone()]]);
    assert!(
        session_agent_message_received_events(&h)
            .iter()
            .any(|m| m.sender_id == prompt.agent_id
                && m.recipient_id == child
                && m.message.body() == "follow-up")
    );
    // The follow-up arrived during the initial inference. Finish both
    // prompts so the watched response includes the follow-up.
    for (index, text) in ["starting", "reviewed"].into_iter().enumerate() {
        let child_prompt = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentPromptCreated(p) if p.agent_id == child => Some(p),
                _ => None,
            })
            .nth(index)
            .expect("child prompt");
        let mut reply = provider_text_response(&child_prompt.agent_prompt_id, child.clone(), text);
        reply.originator = child_prompt.originator;
        h.handle_provider_response_finished(reply)
            .expect("child response");
    }
    assert!(
        session_agent_message_received_events(&h)
            .iter()
            .any(|m| m.sender_id == child
                && m.recipient_id == prompt.agent_id
                && m.kind == tau_proto::AgentMessageKind::WatchResponse
                && m.message.body() == "reviewed")
    );
    h.shutdown().expect("shutdown");
}

fn only_child(h: &Harness, prompt: &AgentPromptCreated, ephemeral: bool) -> tau_proto::AgentId {
    let children: Vec<_> = event_log_events(h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentStarted(s) if s.parent_agent.as_ref() == Some(&prompt.agent_id) => Some(s),
            _ => None,
        })
        .collect();
    let [child] = children.as_slice() else {
        panic!("expected one child: {children:?}")
    };
    assert_eq!(child.ephemeral, ephemeral);
    assert_eq!(
        child.creator,
        Some(tau_proto::AgentCreator::Agent {
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: prompt.agent_id.clone(),
        })
    );
    child.agent_id.clone()
}

#[test]
fn late_exec_delegation_acceptance_keeps_ephemeral_parent_and_retires_call() {
    intercepted_delegation(true);
}

#[test]
fn dropped_exec_delegation_acceptance_reports_error_and_retires_call() {
    intercepted_delegation(false);
}

fn intercepted_delegation(accept_after_vm_exit: bool) {
    let td = TempDir::new().expect("state");
    let (mut h, prompt) = coordinator(&td, true);
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_START_ACCEPTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept acceptance");
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            "r = await tools.agent_start(role='engineer', prompt='review')\nassert isinstance(r, ToolError), r\nprint('rejected', end='')",
        )],
    );
    while h.runtime_io.publication.pending_intercept.is_none() {
        callback(&mut h);
    }
    let calls = nested_calls(&h, "outer", "agent_start");
    assert_eq!(calls.len(), 1);
    let id = &calls[0];
    let runtime = &h.tool_routing.tool_runtime;
    assert!(runtime.exec_inner_calls.contains_key(id) && !runtime.tool_agents.contains_key(id));
    assert!(
        h.delegate_call_owner(&crate::test_connection_id("interceptor"), id)
            .is_none()
    );
    let action = if accept_after_vm_exit {
        h.runtime_io.codemode.retire_agent(&prompt.agent_id);
        InterceptAction::Pass(None)
    } else {
        InterceptAction::Drop
    };
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
    )
    .expect("resolve acceptance");
    if accept_after_vm_exit {
        let child = only_child(&h, &prompt, true);
        assert!(!td.path().join("agents").join(child.as_str()).exists());
    } else {
        assert_snippet_result(&mut h, "rejected");
        assert!(!event_log_contains_any_source(&h, |e| matches!(
            e, Event::AgentStarted(s) if s.parent_agent.as_ref() == Some(&prompt.agent_id)
        )));
    }
    let runtime = &h.tool_routing.tool_runtime;
    assert!(!runtime.exec_inner_calls.contains_key(id));
    assert!(!runtime.pending_tools.contains_key(id));
    assert!(!runtime.peer_internal_tool_agents.contains_key(id));
    h.shutdown().expect("shutdown");
}

/// If a user adopts a side agent while its worker is running,
/// that grants authority to future prompts, not its already issued call.
#[test]
fn print_user_cannot_inherit_user_authority_during_execution() {
    let td = TempDir::new().expect("directory");
    let (mut h, parent) = coordinator(&td, false);
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("engineer")
        .enable_tools
        .push(ToolName::new("exec"));
    batch(
        &mut h,
        &parent,
        &[(
            "outer",
            "main",
            "await tools.agent_start(role='engineer', prompt='side task')",
        )],
    );
    snippet_result(&mut h);
    let child = only_child(&h, &parent, false);
    let cid = h
        .runtime_agent_id_for_target_agent(Some(child.as_str()))
        .expect("child");
    let prompt = event_log_events(&h)
        .into_iter()
        .find_map(|e| match e {
            Event::AgentPromptCreated(p) if p.agent_id == child => Some(p),
            _ => None,
        })
        .expect("child prompt");
    assert!(!prompt.originator.is_user());
    let mut response = provider_tool_response(
        &prompt,
        "running",
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({"code":"print_user('side task')"})),
    );
    response.originator = prompt.originator;
    h.handle_provider_response_finished(response).expect("run");
    assert!(h.is_running_tool_call(&"running".into()));
    // Model the live authority change made by a committed HumanUi input;
    // UI queue scheduling itself is independent of worker settlement.
    let agent = h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("child");
    agent.identity.originator = tau_proto::PromptOriginator::User;
    agent.identity.source_connection = None;
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e,Event::ProviderToolError(r) if r.call_id.as_str()=="running" && r.message.contains("print_user"))
    ));
    h.shutdown().expect("shutdown");
}
