//! Owner-backed searches through the real built-in handler.
use tau_proto::EventName;

use super::*;
use crate::harness::tests::interception::session_discovery::{skill, snapshot};

fn fixture(td: &TempDir) -> Harness {
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::Hybrid);
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("selected role")
        .enable_tools
        .extend(["skill", "cancel"].map(ToolName::new));
    let source = crate::test_connection_id("fixtureguide-owner");
    connect_ready_configured_extension(
        &mut h,
        source.as_str(),
        "packaged",
        tau_proto::ClientKind::Tool,
    );
    let skills = ["fixtureguide", "other"].map(|name| skill(&td.path().join(name), name, None));
    h.apply_fixture_session(&source, snapshot(skills.into(), vec![]));
    h
}

fn arguments() -> CborValue {
    CborValue::Map(vec![
        (
            CborValue::Text("query".into()),
            CborValue::Text("fixtureguide".into()),
        ),
        (
            CborValue::Text("search_content".into()),
            CborValue::Bool(true),
        ),
    ])
}

fn assert_loaded(result: &CborValue) {
    assert_eq!(
        tau_proto::cbor_field(result, "content")
            .and_then(CborValue::as_text)
            .unwrap_or_else(|| panic!("{result:?}"))
            .trim(),
        "body fixtureguide"
    );
}

fn pending(h: &Harness) -> bool {
    h.prompt_coordination
        .context_discovery
        .skill_reads
        .next_deadline()
        .is_some()
}

fn settled(h: &Harness, cid: &AgentId, id: &ToolCallId) {
    assert!(!pending(h));
    for event in event_log_events(h) {
        if let Event::HarnessNotice(notice) = event {
            assert_ne!(
                notice.kind,
                tau_proto::notice_kind::HARNESS_FAILURE,
                "{}",
                notice.message
            );
        }
    }
    let rt = &h.tool_routing.tool_runtime;
    assert!(!rt.pending_tools.contains_key(id));
    assert!(!rt.peer_internal_tool_agents.contains_key(id));
    assert!(!rt.exec_inner_calls.contains_key(id));
    assert!(!rt.pending_terminal_observations.contains_key(id));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[cid]
            .execution
            .tools_in_flight,
        0
    );
}

#[test]
fn nested_skill_cancellation_reaches_python_and_releases_the_read() {
    let td = TempDir::new().expect("state");
    let mut h = fixture(&td);
    let prompt = start_exec_prompt(&mut h, true);
    let cid = ensure_test_user_agent(&mut h);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            r#"
job = tools.skill(query='fixtureguide', search_content=True)
assert await tools.cancel(handle=job.handle) is None
assert (await job).cancelled
print('cancelled', end='')
"#,
        )],
    );
    while h.next_tool_cancellation_deadline().is_none() {
        callback(&mut h);
    }
    let id = nested_calls(&h, "outer", "skill")
        .pop()
        .expect("nested skill");
    assert!(pending(&h));
    h.process_tool_cancellation_deadlines(Instant::now());
    assert!(!pending(&h));
    assert_snippet_result(&mut h, "cancelled");
    assert!(skill_fixture::serve_one(&mut h));
    assert!(!skill_fixture::serve_one(&mut h));
    settled(&h, &cid, &id);
    h.shutdown().expect("shutdown");
}

fn direct(td: &TempDir, background: bool, sibling: bool) -> (Harness, AgentId, ToolCallId) {
    let mut h = fixture(td);
    let cid = ensure_test_user_agent(&mut h);
    if sibling {
        connect_test_tool(&mut h, "worker");
        h.tool_routing.registry.register(
            &crate::test_connection_id("worker"),
            shared_test_tool_spec("slow"),
        );
    }
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("find a skill".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    let id: ToolCallId = "query".into();
    let mut response = provider_tool_response(&prompt, id.as_str(), "skill", arguments());
    if sibling {
        response.output_items.extend(
            provider_tool_response(&prompt, "z-sibling", "slow", CborValue::Map(vec![]))
                .output_items,
        );
    }
    h.handle_provider_response_finished(response)
        .expect("provider response");
    assert!(pending(&h));
    if background {
        crate::InternalToolHost::new(&mut h)
            .background_tool_call(&id, CborValue::Text("running".into()));
        assert!(h.tool_routing.tool_runtime.tool_turn.is_backgrounded(&id));
        assert!(pending(&h));
    }
    (h, cid, id)
}

#[test]
fn background_query_finishes_only_after_all_reads_or_timeout() {
    for timeout in [false, true] {
        let td = TempDir::new().expect("state");
        let (mut h, cid, id) = direct(&td, true, false);
        assert!(skill_fixture::serve_one(&mut h));
        assert!(pending(&h));
        if timeout {
            h.expire_skill_reads(None, Instant::now() + Duration::from_secs(60));
        }
        skill_fixture::serve(&mut h);
        settled(&h, &cid, &id);
        let results = event_log_events(&h)
            .into_iter()
            .filter(|e| {
                matches!(e, Event::ToolBackgroundResult(r) if r.call_id == id)
                    || matches!(e, Event::ToolBackgroundError(r) if r.call_id == id)
            })
            .collect::<Vec<_>>();
        match &results[..] {
            [Event::ToolBackgroundError(e)] if timeout => {
                assert_eq!(e.message, "skill-failed");
                assert!(
                    tau_proto::ToolOutput::from_cbor(e.details.as_ref().expect("details"))
                        .expect("skill error")
                        .body_text()
                        .contains("timed out")
                );
            }
            [Event::ToolBackgroundResult(r)] if !timeout => assert_loaded(&r.result),
            _ => panic!("{results:?}"),
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn configured_peer_search_settles_without_a_transcript_entry() {
    let td = TempDir::new().expect("state");
    let mut h = fixture(&td);
    connect_ready_configured_extension(
        &mut h,
        "requester",
        "configured-requester",
        tau_proto::ClientKind::Core,
    );
    let cid = ensure_test_user_agent(&mut h);
    let id: ToolCallId = "peer-query".into();
    let nodes = default_agent_tree(&h).nodes().len();
    let request = tau_proto::ToolRequest {
        call_id: id.clone(),
        tool_name: ToolName::new("skill"),
        tool_type: tau_proto::ToolType::Function,
        arguments: arguments(),
        agent_id: durable_agent_id_for_conversation(&h, &cid),
        originator: tau_proto::PromptOriginator::Extension {
            name: crate::test_extension_name("configured-requester"),
            query_id: "query".into(),
        },
    };
    h.handle_extension_event(
        "requester",
        TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
            event: Box::new(Event::ToolRequest(request)),
            persist: false,
        })),
    )
    .expect("peer request");
    assert!(pending(&h));
    assert!(!h.is_running_cancellable_tool_call_for(&cid, &id));
    skill_fixture::serve(&mut h);
    settled(&h, &cid, &id);
    let results = event_log_events(&h)
        .into_iter()
        .filter_map(|e| match e {
            Event::ToolResult(r) if r.call_id == id => Some(r.result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    assert_loaded(&results[0]);
    assert_eq!(default_agent_tree(&h).nodes().len(), nodes);
    h.shutdown().expect("shutdown");
}

fn hold(h: &mut Harness, name: EventName) {
    connect_test_tool(h, "hold");
    h.handle_extension_event(
        "hold",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(name)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
}

fn release(h: &mut Harness) {
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.handle_extension_event(
        "hold",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass");
    assert!(h.runtime_io.publication.pending_intercept.is_none());
}

#[test]
fn ui_teardown_retires_search_once_across_interception() {
    for (background, park) in [
        (false, Some(EventName::TOOL_CANCELLED)),
        (false, Some(EventName::TOOL_CANCEL_REQUEST)),
        (true, Some(EventName::TOOL_BACKGROUND_ERROR)),
        (true, Some(EventName::TOOL_CANCEL_REQUEST)),
        (true, None),
    ] {
        let td = TempDir::new().expect("state");
        let (mut h, cid, id) = direct(&td, background, false);
        if let Some(name) = park.clone() {
            hold(&mut h, name);
        }
        let waiting = h.cancel_remaining_tool_calls(
            &cid,
            vec![id.clone()],
            BackgroundCompletionPromptMode::QueuePassive,
        );
        assert_eq!(waiting, !background, "{park:?}");
        assert!(!pending(&h));
        assert!(skill_fixture::serve_one(&mut h));
        assert!(!skill_fixture::serve_one(&mut h));
        if park.is_some() {
            release(&mut h);
        }
        settled(&h, &cid, &id);
        let events = event_log_events(&h);
        let terminal = events
            .iter()
            .filter(|e| {
                matches!(e, Event::ToolCancelled(c) if c.call_id == id)
                    || matches!(e, Event::ToolBackgroundError(c) if c.call_id == id)
            })
            .collect::<Vec<_>>();
        match &terminal[..] {
            [Event::ToolCancelled(_)] if !background => (),
            [Event::ToolBackgroundError(e)] if background => {
                assert_eq!(e.outcome, tau_proto::ToolBackgroundErrorOutcome::Cancelled);
            }
            _ => panic!("{park:?}: {terminal:?}"),
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn ui_cancel_keeps_background_skill_notice_passive_after_the_turn() {
    for parked in [false, true] {
        let td = TempDir::new().expect("state");
        let (mut h, cid, id) = direct(&td, true, true);
        assert!(h.is_running_tool_call(&"z-sibling".into()));
        if parked {
            hold(&mut h, EventName::TOOL_BACKGROUND_ERROR);
        }
        h.handle_cancel_prompt(
            crate::harness::harness_connection_id(),
            &tau_proto::UiCancelPrompt {
                session_id: test_session_id("s1"),
                target_agent_id: Some(durable_agent_id_for_conversation(&h, &cid)),
                agent_prompt_id: None,
            },
        );
        assert!(!pending(&h));
        skill_fixture::serve(&mut h);
        if parked {
            release(&mut h);
        }
        settled(&h, &cid, &id);
        h.try_advance_queue();
        let agent = &h.agent_runtime.agent_registry.agents[&cid];
        assert!(matches!(agent.turn.turn_state, AgentTurnState::Idle));
        assert!(agent.dispatch.pending_cancel.is_none());
        assert_eq!(agent.dispatch.pending_prompts.len(), 1, "parked: {parked}");
        let notice = &agent.dispatch.pending_prompts[0];
        assert_eq!(notice.text, background_completion_prompt(&id));
        assert!(notice.is_passive_background_completion());
        h.shutdown().expect("shutdown");
    }
}
