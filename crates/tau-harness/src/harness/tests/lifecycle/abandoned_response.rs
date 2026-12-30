//! Rewinding between an ordinary checkpoint and its successor.
use tau_proto::{FinalStatusDisposition, UiTreeNavigationTarget};

use super::super::{cli_messaging, dispatch};
use super::*;

fn navigate(h: &mut Harness, agent: &AgentId, target: UiTreeNavigationTarget) {
    h.handle_ui_navigate_tree(
        &crate::test_connection_id("ui"),
        tau_proto::UiNavigateTree {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent.clone()),
            target,
        },
    )
    .expect("navigate");
}

fn assert_fresh_turn(h: &mut Harness, agent: &AgentId, queued: bool) {
    let before = if queued { 2 } else { 1 };
    if !queued {
        h.submit_prompt_to_agent(
            test_session_id("s1"),
            agent.as_str(),
            PendingPrompt::user("independent".into()),
        )
        .expect("submit");
    }
    assert_eq!(
        dispatch::event_log_count(h, |e| matches!(e, Event::AgentOuterTurnStarted(_))),
        before + 1
    );
    let fresh = read_nth_prompt_created(h, before);
    assert_eq!(prompt_context_contains(&fresh, "sibling answer"), queued);
    assert!(prompt_context_contains(&fresh, "independent"));
    for old in [
        "original",
        "literal CLI",
        "candidate",
        "Stable partial answer",
    ] {
        assert!(!prompt_context_contains(&fresh, old), "{old}");
    }
}

#[test]
fn abandoned_continue() {
    for queued in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let target = if queued {
            h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("sibling".into()))
                .expect("sibling");
            let sibling = read_nth_prompt_created(&h, 0);
            h.handle_provider_response_finished(dispatch::provider_text_response(
                &sibling.agent_prompt_id,
                sibling.agent_id.clone(),
                "sibling answer",
            ))
            .expect("sibling answer");
            let node = h.agent_runtime.agent_registry.agents[&cid]
                .identity
                .head
                .expect("sibling node");
            navigate(&mut h, &sibling.agent_id, UiTreeNavigationTarget::Root);
            UiTreeNavigationTarget::Node(node)
        } else {
            UiTreeNavigationTarget::Root
        };
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("original".into()))
            .expect("dispatch");
        let first = read_nth_prompt_created(&h, usize::from(queued));
        let agent = &first.agent_id;
        navigate(&mut h, agent, target);
        if queued {
            h.submit_prompt_to_agent(
                test_session_id("s1"),
                agent.as_str(),
                PendingPrompt::user("independent".into()),
            )
            .expect("submit");
        }
        h.handle_provider_response_finished(response_continuation::partial_response(&first))
            .expect("partial");
        assert_eq!(
            dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
            1 + usize::from(queued)
        );
        if !queued {
            assert_eq!(
                h.agent_runtime.agent_registry.agents[&cid].identity.head,
                None
            );
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(agent.as_str())
                .expect("records");
            let response = records
                .iter()
                .find(|r| matches!(r.event, Event::ProviderResponseFinished(_)))
                .expect("response");
            let tree = h
                .session_runtime
                .agent_store
                .agent(agent.as_str())
                .expect("tree");
            let node = tree
                .assistant_response_node_for_durable_event_seq(response.seq)
                .expect("partial node");
            navigate(&mut h, agent, UiTreeNavigationTarget::Node(node));
            assert_eq!(
                dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
                1
            );
            h.shutdown().expect("shutdown");
            drop(h);
            wait_for_session_unlock(temp.path(), "s1");
            h = quiet_provider_harness_with_start_reason(
                temp.path(),
                tau_proto::SessionStartReason::Resume,
            )
            .expect("resume");
            assert_eq!(
                dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
                0
            );
            h.shutdown().expect("shutdown");
        } else {
            assert_fresh_turn(&mut h, agent, true);
        }
    }
}

fn challenge(h: &mut Harness, agent: &AgentId, cli: bool) -> ProviderResponseFinished {
    if cli {
        let (connection, mut reader) = cli_messaging::caller(h);
        cli_messaging::deliver_with_schema(
            h,
            &connection,
            agent.clone(),
            true,
            Some(r#"{"type":"object"}"#.into()),
        );
        assert!(reader.read_message().expect("ack").is_some());
    } else {
        h.submit_prompt_to_agent(
            test_session_id("s1"),
            agent.as_str(),
            PendingPrompt::user("original".into()),
        )
        .expect("submit");
    }
    let first = read_nth_prompt_created(h, 0);
    dispatch::provider_text_response(
        &first.agent_prompt_id,
        agent.clone(),
        "candidate\ntau-status: working - Checking\ntau-request-attention: Review",
    )
}

#[test]
fn abandoned_challenge() {
    for cli in [true, false] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("start");
        h.install_internal_tool_handlers(vec![Arc::new(dispatch::RejectingStatusTool)]);
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        let role = h.role_name_for_agent_id(&cid);
        h.config
            .available_roles
            .get_mut(&role)
            .expect("role")
            .enable_tools
            .push(ToolName::new("request_attention"));
        let response = challenge(&mut h, &agent, cli);
        navigate(&mut h, &agent, UiTreeNavigationTarget::Root);
        h.handle_provider_response_finished(response.clone())
            .expect("candidate");
        h.handle_provider_response_finished(response)
            .expect("duplicate");
        assert_eq!(
            dispatch::event_log_count(
                &h,
                |e| matches!(e, Event::ProviderResponseFinished(r) if r.final_status_disposition == FinalStatusDisposition::Challenged)
            ),
            1
        );
        assert_eq!(
            dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptSteered(_))),
            0
        );
        assert_eq!(
            dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
            1
        );
        assert_eq!(
            dispatch::event_log_count(&h, |e| matches!(e, Event::AgentAttentionRequested(_))),
            1
        );
        let runtime = &h.agent_runtime.agent_registry.agents[&cid];
        assert_eq!(runtime.turn.work_status.title(), Some("Checking"));
        assert_eq!(runtime.identity.head, None);
        if cli {
            let address = h
                .peer_messaging
                .cli_replies
                .keys()
                .next()
                .expect("address")
                .clone();
            h.publish_cli_response(&address, "{}".into())
                .expect("still open");
        }
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("committed challenge");
        let finish = records
            .iter()
            .position(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
            .expect("finish");
        assert_fresh_turn(&mut h, &agent, false);
        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(temp.path(), "s1");
        for cut in [finish, finish + 1] {
            dispatch::rewrite_agent_records(temp.path(), &agent, &records[..cut]);
            let mut resumed = quiet_provider_harness_with_start_reason(
                temp.path(),
                tau_proto::SessionStartReason::Resume,
            )
            .expect("resume");
            assert_eq!(
                dispatch::event_log_count(&resumed, |e| matches!(e, Event::AgentPromptCreated(_))),
                0
            );
            assert!(resumed.peer_messaging.cli_replies.is_empty());
            let tree = resumed
                .session_runtime
                .agent_store
                .agent(agent.as_str())
                .expect("tree");
            assert_eq!(tree.head(), None);
            assert!(tree.response_continuation_finish_repair().is_none());
            resumed.shutdown().expect("shutdown");
            drop(resumed);
            wait_for_session_unlock(temp.path(), "s1");
        }
    }
}

#[test]
fn abandoned_held_challenge_suffix() {
    for reject_first in [false, true] {
        check_held_challenge(reject_first, None, true);
    }
    for restart in [false, true] {
        check_held_challenge(false, Some(restart), true);
    }
    check_held_challenge(false, Some(true), false);
}

fn check_held_challenge(reject_first: bool, reselect_after_restart: Option<bool>, cli: bool) {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    h.install_internal_tool_handlers(vec![Arc::new(dispatch::RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let response = challenge(&mut h, &agent, cli);
    let _frames = connect_test_tool(&mut h, "hold");
    h.handle_extension_event(
        "hold",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_STEERED),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("hold");
    h.handle_provider_response_finished(response)
        .expect("candidate");
    navigate(&mut h, &agent, UiTreeNavigationTarget::Root);
    for index in 0..2 {
        if reject_first && index == 1 {
            reject_next_semantic_admission(&h);
        }
        if h.runtime_io.publication.pending_intercept.is_none() {
            break;
        }
        h.handle_extension_event(
            "hold",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("pass");
    }
    assert!(
        h.runtime_io.publication.pending_intercept.is_none(),
        "obsolete suffix must not hold the lane"
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid].identity.head,
        None
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptSteered(_))),
        usize::from(!reject_first)
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
        1
    );
    let Some(restart) = reselect_after_restart else {
        assert_fresh_turn(&mut h, &agent, false);
        return;
    };
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    let response = records
        .iter()
        .find_map(|r| tree.assistant_response_node_for_durable_event_seq(r.seq))
        .expect("candidate");
    let steer = records
        .iter()
        .find(|r| matches!(r.event, Event::AgentPromptSteered(_)))
        .and_then(|r| tree.node_for_durable_event_seq(r.seq))
        .expect("first steer");
    if restart {
        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(temp.path(), "s1");
        h = quiet_provider_harness_with_start_reason(
            temp.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("resume");
        assert!(h.peer_messaging.cli_replies.is_empty());
    }
    let initial = usize::from(!restart);
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(response));
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        initial
    );
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(steer));
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        initial + 1
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnStarted(_))),
        initial + 1
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptSteered(_))),
        initial
    );
    let next = read_nth_prompt_created(&h, initial);
    assert_eq!(prompt_context_contains(&next, "message tool"), cli);
    assert_eq!(
        prompt_context_contains(&next, crate::harness::WORKING_FINAL_STATUS_REMINDER),
        !cli
    );
    if !cli {
        // Crash with the steer selected again, before its new dispatch.
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("events");
        let moved = records
            .iter()
            .rposition(|r| matches!(r.event, Event::AgentHeadMoved(_)))
            .expect("reselection");
        let resumed = restart_at(h, &temp, &agent, &records[..=moved]);
        assert_eq!(
            dispatch::event_log_count(&resumed, |e| matches!(e, Event::AgentOuterTurnStarted(_))),
            1
        );
        assert!(prompt_context_contains(
            &read_nth_prompt_created(&resumed, 0),
            crate::harness::WORKING_FINAL_STATUS_REMINDER
        ));
    }
}

/// Reselecting before the response keeps both reminders and the original turn.
#[test]
fn reselected_challenge_is_delivered_once() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    h.install_internal_tool_handlers(vec![Arc::new(dispatch::RejectingStatusTool)]);
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let response = challenge(&mut h, &agent, true);
    let original = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("CLI node");
    navigate(&mut h, &agent, UiTreeNavigationTarget::Root);
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(original));
    h.handle_provider_response_finished(response)
        .expect("candidate");
    let next = read_nth_prompt_created(&h, 1);
    for needle in [
        "literal CLI",
        "candidate",
        "message tool",
        crate::harness::WORKING_FINAL_STATUS_REMINDER,
    ] {
        assert!(prompt_context_contains(&next, needle), "{needle}");
    }
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnStarted(_))),
        1
    );
    h.handle_provider_response_finished(dispatch::provider_text_response(
        &next.agent_prompt_id,
        agent,
        "done\ntau-status: done - Done",
    ))
    .expect("accept");
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptSteered(_))),
        2
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
        1
    );
}

fn hold_events(h: &mut Harness, selectors: Vec<EventSelector>) {
    connect_test_tool(h, "hold");
    h.handle_extension_event(
        "hold",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors,
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("hold");
}

fn pass(h: &mut Harness) {
    h.handle_extension_event(
        "hold",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass");
}

fn user(h: &mut Harness, agent: &AgentId, text: &str) {
    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: text.to_owned(),
            agent_id: agent.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("user");
}

/// The deferred move commits after Continue but before its successor.
/// Independent input waits for the old finish and notifies the same watcher a
/// second time.
#[test]
fn deferred_continue_navigation_before_checkpoint() {
    check_before_checkpoint(false);
}

#[test]
fn deferred_tool_navigation_before_checkpoint() {
    check_before_checkpoint(true);
}

fn deferred_response(first: &AgentPromptCreated, tool: bool) -> ProviderResponseFinished {
    if tool {
        dispatch::provider_tool_response(
            first,
            "info-call",
            "self_info",
            CborValue::Map(Vec::new()),
        )
    } else {
        response_continuation::partial_response(first)
    }
}

fn assert_tool_result(h: &Harness) {
    assert_eq!(
        dispatch::event_log_count(
            h,
            |e| matches!(e, Event::ProviderToolResult(r) if r.call_id.as_str() == "info-call")
        ),
        1
    );
}

fn check_before_checkpoint(tool: bool) {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    enable_test_role_tools(&mut h, &["self_info"]);
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let watcher = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher);
    finish_test_agent_context_wait(&mut h, &watcher_id);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&watcher)
        .expect("watcher")
        .turn
        .turn_state = AgentTurnState::AgentThinking {
        agent_prompt_id: test_agent_prompt_id("watcher-busy"),
    };
    h.set_agent_watch(
        watcher_id.as_str(),
        agent.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    user(&mut h, &agent, "original");
    let first = read_nth_prompt_created(&h, 0);
    hold_events(
        &mut h,
        vec![
            EventSelector::Exact(if tool {
                tau_proto::EventName::PROVIDER_TOOL_RESULT
            } else {
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED
            }),
            EventSelector::Exact(tau_proto::EventName::AGENT_OUTER_TURN_FINISHED),
        ],
    );
    h.handle_provider_response_finished(deferred_response(&first, tool))
        .expect("partial");
    navigate(&mut h, &agent, UiTreeNavigationTarget::Root);
    pass(&mut h);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    if tool {
        assert_tool_result(&h);
    }
    let boundary = records
        .iter()
        .position(|r| {
            if tool {
                matches!(r.event, Event::ProviderToolResult(_))
            } else {
                matches!(r.event, Event::ProviderResponseFinished(_))
            }
        })
        .expect("closing event");
    assert!(
        records[boundary + 1..]
            .iter()
            .any(|r| matches!(r.event, Event::AgentHeadMoved(_)))
    );
    let node = tau_core::AgentTree::from_events(agent.clone(), &records[..=boundary])
        .head()
        .expect("boundary");
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "old finish"
    );
    user(&mut h, &agent, "independent");
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentInferenceDispatchStarted(_))),
        1
    );
    pass(&mut h);
    let second = read_nth_prompt_created(&h, 1);
    assert!(prompt_context_contains(&second, "independent"));
    assert!(!prompt_context_contains(&second, "Stable partial answer"));
    assert_eq!(
        dispatch::event_log_count(
            &h,
            |e| matches!(e, Event::AgentMessageReceived(m) if m.kind == tau_proto::AgentMessageKind::WatchPrompt)
        ),
        2
    );
    h.handle_provider_response_finished(deferred_response(&first, tool))
        .expect("late duplicate");
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(node));
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let turns: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.event {
            Event::AgentPromptStarted(started) => started.outer_turn_id.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(turns.len(), 2);
    assert_ne!(turns[0], turns[1]);
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
        1
    );
    assert!(!h.has_pending_response_continuation(&cid));
    let cold = tau_core::AgentTree::from_events(agent, &records);
    assert!(cold.pending_inference_continuation().is_none());
}

/// Navigation after rejected checkpoint admission retires the CLI turn; a
/// committed successor instead retains ownership until its response.
#[test]
fn deferred_continue_navigation_after_checkpoint_attempt() {
    check_checkpoint_attempt(false);
}

#[test]
fn deferred_tool_navigation_after_checkpoint_attempt() {
    check_checkpoint_attempt(true);
}

fn check_checkpoint_attempt(tool: bool) {
    for rejected in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("start");
        enable_test_role_tools(&mut h, &["self_info"]);
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        let (connection, mut reader) = cli_messaging::caller(&mut h);
        cli_messaging::deliver_with_schema(&mut h, &connection, agent.clone(), true, None);
        assert!(reader.read_message().expect("ack").is_some());
        let first = read_nth_prompt_created(&h, 0);
        hold_events(
            &mut h,
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            )],
        );
        h.handle_provider_response_finished(deferred_response(&first, tool))
            .expect("partial");
        if tool {
            assert_tool_result(&h);
        }
        if rejected {
            reject_next_semantic_admission(&h);
        }
        pass(&mut h);
        assert_eq!(h.has_pending_response_continuation(&cid), rejected);
        navigate(&mut h, &agent, UiTreeNavigationTarget::Root);
        assert_eq!(
            dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
            usize::from(rejected)
        );
        if !rejected {
            let successor = read_nth_prompt_created(&h, 1);
            h.submit_prompt_to_agent(
                test_session_id("s1"),
                agent.as_str(),
                PendingPrompt::user("independent".into()),
            )
            .expect("queue");
            h.handle_provider_response_finished(response_continuation::partial_response(
                &successor,
            ))
            .expect("off-branch continuation");
            pass(&mut h);
            let fresh = read_nth_prompt_created(&h, 2);
            assert!(prompt_context_contains(&fresh, "independent"));
            for old in ["literal CLI", "Stable partial answer"] {
                assert!(!prompt_context_contains(&fresh, old), "{old}");
            }
            assert!(
                !fresh.context.flatten().iter().any(|item| matches!(
                    item,
                    ContextItem::ToolCall(_) | ContextItem::ToolResult(_)
                ))
            );
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(agent.as_str())
                .expect("events");
            let turns: Vec<_> = records
                .iter()
                .filter_map(|r| match &r.event {
                    Event::AgentPromptStarted(started) => started.outer_turn_id.as_ref(),
                    _ => None,
                })
                .collect();
            assert_eq!(turns.len(), 3);
            assert_eq!(turns[0], turns[1]);
            assert_ne!(turns[1], turns[2]);
            let handoff: Vec<_> = records
                .iter()
                .map(|record| &record.event)
                .filter(|event| {
                    matches!(
                        event,
                        Event::ProviderResponseFinished(_)
                            | Event::AgentOuterTurnFinished(_)
                            | Event::AgentInferenceDispatchStarted(_)
                    )
                })
                .collect();
            assert!(matches!(
                handoff.as_slice(),
                [
                    Event::AgentInferenceDispatchStarted(_),
                    Event::ProviderResponseFinished(_),
                    Event::AgentInferenceDispatchStarted(_),
                    Event::ProviderResponseFinished(response),
                    Event::AgentOuterTurnFinished(finish),
                    Event::AgentInferenceDispatchStarted(start),
                ] if response.agent_prompt_id == successor.agent_prompt_id
                    && &finish.outer_turn_id == turns[0]
                    && start.agent_prompt_id == fresh.agent_prompt_id
            ));
            continue;
        }
        h.drain_capacity_rejected_idle_dispatches(&HashSet::from([cid]));
        user(&mut h, &agent, "independent");
        pass(&mut h);
        let second = read_nth_prompt_created(&h, 1);
        assert!(prompt_context_contains(&second, "independent"));
        assert!(!prompt_context_contains(&second, "literal CLI"));
        h.handle_provider_response_finished(dispatch::provider_text_response(
            &second.agent_prompt_id,
            agent.clone(),
            "done",
        ))
        .expect("final");
        assert_eq!(
            dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptSteered(_))),
            0
        );
        assert_eq!(
            dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
            2
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("events");
        let turns: Vec<_> = records
            .iter()
            .filter_map(|r| match &r.event {
                Event::AgentPromptStarted(started) => started.outer_turn_id.as_ref(),
                _ => None,
            })
            .collect();
        assert_eq!(turns.len(), 2);
        assert_ne!(turns[0], turns[1]);
        if tool {
            assert_tool_result(&h);
        }
        let address = h
            .peer_messaging
            .cli_replies
            .keys()
            .next()
            .expect("address")
            .clone();
        h.publish_cli_response(&address, "reply".into())
            .expect("still open");
    }
}

/// Passive context below the deferred response still belongs to the same turn.
#[test]
fn deferred_continue_navigation_to_descendant() {
    check_descendant(false);
}

#[test]
fn deferred_tool_navigation_to_descendant() {
    check_descendant(true);
}

fn check_descendant(tool: bool) {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    enable_test_role_tools(&mut h, &["self_info"]);
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    user(&mut h, &agent, "original");
    let first = read_nth_prompt_created(&h, 0);
    hold_events(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
        )],
    );
    h.handle_provider_response_finished(deferred_response(&first, tool))
        .expect("partial");
    reject_next_semantic_admission(&h);
    pass(&mut h);
    let descendant = h
        .append_direct_agent_semantic_event(
            agent.as_str(),
            tau_core::AgentEventParent::InheritHead,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: agent.clone(),
                text: "passive descendant".into(),
                inference_activation: false,
                message_class: Default::default(),
            }),
        )
        .expect("descendant")
        .selected_head_id
        .expect("node");
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(descendant));
    h.drain_capacity_rejected_idle_dispatches(&HashSet::from([cid]));
    pass(&mut h);
    let successor = read_nth_prompt_created(&h, 1);
    if tool {
        assert_tool_result(&h);
    } else {
        assert!(prompt_context_contains(&successor, "Stable partial answer"));
    }
    assert!(prompt_context_contains(&successor, "passive descendant"));
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnStarted(_))),
        1
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
        0
    );
}

/// A selected aggregate survives rejected admission, but leaving and returning
/// before any new checkpoint must not revive abandoned work.
#[test]
fn deferred_tool_reselection_before_new_input() {
    for leave in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("start");
        enable_test_role_tools(&mut h, &["self_info"]);
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        user(&mut h, &agent, "original");
        let first = read_nth_prompt_created(&h, 0);
        hold_events(
            &mut h,
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            )],
        );
        h.handle_provider_response_finished(deferred_response(&first, true))
            .expect("tool");
        reject_next_semantic_admission(&h);
        pass(&mut h);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("events");
        let cold = tau_core::AgentTree::from_events(agent.clone(), &records);
        let node = cold.head().expect("aggregate");
        assert!(cold.pending_tool_round_continuation().is_some());
        if leave {
            navigate(&mut h, &agent, UiTreeNavigationTarget::Root);
            navigate(&mut h, &agent, UiTreeNavigationTarget::Node(node));
        }
        h.drain_capacity_rejected_idle_dispatches(&HashSet::from([cid.clone()]));
        if !leave {
            pass(&mut h);
            let _successor = read_nth_prompt_created(&h, 1);
        }
        assert!(h.runtime_io.publication.pending_intercept.is_none());
        assert!(!h.has_pending_response_continuation(&cid));
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("events");
        assert!(
            tau_core::AgentTree::from_events(agent, &records)
                .pending_inference_boundary()
                .is_none()
        );
        assert_eq!(
            dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
            usize::from(leave)
        );
        assert_tool_result(&h);
    }
}

fn restart_at(
    mut h: Harness,
    temp: &TempDir,
    agent: &AgentId,
    records: &[tau_core::PersistedAgentEvent],
) -> Harness {
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(temp.path(), "s1");
    dispatch::rewrite_agent_records(temp.path(), agent, records);
    quiet_provider_harness_with_start_reason(temp.path(), tau_proto::SessionStartReason::Resume)
        .expect("resume")
}

/// The head move is durable but the live idle queue and its finish are lost.
#[test]
fn restart_after_abandoning_unclaimed_continue() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    let agent = start_with_continues(&mut h, 0);
    let first = read_nth_prompt_created(&h, 0);
    hold_events(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
        )],
    );
    h.handle_provider_response_finished(response_continuation::partial_response(&first))
        .expect("partial");
    reject_next_semantic_admission(&h);
    pass(&mut h);
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    let node = tree.head().expect("partial");
    let turn = tree.response_continuation_outer_turn().expect("open turn");
    assert!(tree.pending_response_continuation().is_some());
    navigate(&mut h, &agent, UiTreeNavigationTarget::Root);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    let moved = records
        .iter()
        .position(|r| matches!(r.event, Event::AgentHeadMoved(_)))
        .expect("move");
    assert!(
        !records[..=moved]
            .iter()
            .any(|r| matches!(r.event, Event::AgentOuterTurnFinished(_)))
    );
    h = restart_at(h, &temp, &agent, &records[..=moved]);
    assert_eq!(
        dispatch::event_log_count(
            &h,
            |e| matches!(e, Event::AgentOuterTurnFinished(f) if f.outer_turn_id == turn)
        ),
        1
    );
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(node));
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        0
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    h = restart_at(h, &temp, &agent, &records);
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    assert_eq!(tree.head(), Some(node));
    assert!(tree.pending_response_continuation().is_none());
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(
            e,
            Event::AgentPromptCreated(_) | Event::AgentOuterTurnFinished(_)
        )),
        0
    );
}

fn start_with_continues(h: &mut Harness, count: usize) -> AgentId {
    let cid = ensure_test_user_agent(h);
    let agent = durable_agent_id_for_conversation(h, &cid);
    user(h, &agent, "original");
    for index in 0..count {
        let prompt = read_nth_prompt_created(h, index);
        h.handle_provider_response_finished(response_continuation::partial_response(&prompt))
            .expect("partial");
    }
    agent
}

/// Rewind onto the last claimed Continue, after the tool result commits but
/// before its successor checkpoint. Crash between the move and the finish.
fn rewind_exhausted_turn(temp: &TempDir) -> (Harness, AgentId, tau_core::NodeId) {
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    enable_test_role_tools(&mut h, &["self_info"]);
    let agent = start_with_continues(&mut h, 16);
    let ancestor = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree")
        .head()
        .expect("partial");
    let last = read_nth_prompt_created(&h, 16);
    hold_events(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
        )],
    );
    h.handle_provider_response_finished(deferred_response(&last, true))
        .expect("tool");
    reject_next_semantic_admission(&h);
    pass(&mut h);
    let aggregate = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree")
        .head()
        .expect("aggregate");
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(ancestor));
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    let finish = records
        .iter()
        .position(|r| matches!(r.event, Event::AgentOuterTurnFinished(_)))
        .expect("finish");
    let cut = &records[..finish];
    let tree = tau_core::AgentTree::try_from_events(agent.clone(), cut).expect("replay");
    assert_eq!(tree.head(), Some(ancestor));
    assert_eq!(tree.response_continuation_count(), 16);
    assert!(tree.pending_inference_boundary().is_none());
    let h = restart_at(h, temp, &agent, cut);
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(
            e,
            Event::AgentPromptCreated(_) | Event::AgentOuterTurnFinished(_)
        )),
        0
    );
    (h, agent, aggregate)
}

#[test]
fn restored_budget_for_independent_input() {
    check_independent_budget(false);
}

#[test]
fn restored_budget_for_independent_interrupted_checkpoint() {
    check_independent_budget(true);
}

fn check_independent_budget(interrupt: bool) {
    let temp = TempDir::new().expect("temp");
    let (mut h, agent, _) = rewind_exhausted_turn(&temp);
    user(&mut h, &agent, "independent");
    if interrupt {
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("events");
        let checkpoint = records
            .iter()
            .rposition(|r| matches!(r.event, Event::AgentInferenceDispatchStarted(_)))
            .expect("checkpoint");
        h = restart_at(h, &temp, &agent, &records[..=checkpoint]);
    }
    let prompt = read_nth_prompt_created(&h, 0);
    assert!(prompt_context_contains(&prompt, "independent"));
    h.handle_provider_response_finished(response_continuation::partial_response(&prompt))
        .expect("partial");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    let response = records
        .iter()
        .find_map(|r| match &r.event {
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == prompt.agent_prompt_id =>
            {
                Some(response)
            }
            _ => None,
        })
        .expect("terminal");
    assert_eq!(
        response.stop_reason,
        tau_proto::ProviderStopReason::Continue,
        "{:?}",
        response.error
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnStarted(_))),
        1
    );
    let tree = tau_core::AgentTree::try_from_events(agent, &records).expect("replay");
    assert_eq!(tree.response_continuation_count(), 1);
}

#[test]
fn restored_budget_after_aggregate_reselection() {
    let temp = TempDir::new().expect("temp");
    let (mut h, agent, aggregate) = rewind_exhausted_turn(&temp);
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(aggregate));
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    h = restart_at(h, &temp, &agent, &records);
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(response_continuation::partial_response(&prompt))
        .expect("partial");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::ProviderToolResult(_)))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::AgentOuterTurnStarted(_)))
            .count(),
        1
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert!(records.iter().any(|r| {
        matches!(&r.event, Event::ProviderResponseFinished(res)
            if res.agent_prompt_id == prompt.agent_prompt_id
                && res.failure_kind == Some(tau_proto::ProviderFailureKind::RequestRejected))
    }));
}

#[test]
fn restored_budget_before_successor_prompt_start() {
    for compact in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("start");
        if compact {
            response_continuation::enable_partial_preflight(&mut h);
        }
        let cid = ensure_test_user_agent(&mut h);
        let agent = durable_agent_id_for_conversation(&h, &cid);
        user(&mut h, &agent, "original");
        let first = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(response_continuation::partial_response(&first))
            .expect("partial");
        if compact {
            let prompt = read_nth_prompt_created(&h, 1);
            h.handle_provider_response_finished(dispatch::standalone_compaction_success_response(
                &prompt, "Summary",
            ))
            .expect("compact");
        }
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("events");
        let checkpoint = records
            .iter()
            .rposition(|r| matches!(r.event, Event::AgentInferenceDispatchStarted(_)))
            .expect("checkpoint");
        h = restart_at(h, &temp, &agent, &records[..=checkpoint]);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("retry events");
        let interrupted = records.iter().position(|r| matches!(&r.event, Event::ProviderResponseFinished(res) if res.interrupted_retry)).expect("interrupted");
        let cut = tau_core::AgentTree::try_from_events(agent.clone(), &records[..=interrupted])
            .expect("retry replay");
        assert_eq!(
            cut.restored_response_turn(
                cut.inference_dispatch_recovery().as_ref(),
                cut.standalone_compaction_recovery().as_ref()
            ),
            cut.prompt_started(&first.agent_prompt_id)
                .expect("original")
                .outer_turn_id
        );
        let retry = read_nth_prompt_created(&h, 0);
        let tree = h
            .session_runtime
            .agent_store
            .agent(agent.as_str())
            .expect("tree");
        assert_eq!(tree.response_continuation_count(), 1);
        assert_eq!(
            tree.prompt_started(&retry.agent_prompt_id)
                .expect("retry")
                .outer_turn_id,
            tree.prompt_started(&first.agent_prompt_id)
                .expect("original")
                .outer_turn_id
        );
    }
}

/// A selected occurrence can supply the cut for a still-unclaimed continuation.
#[test]
fn restored_budget_for_later_occurrence_cut() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    user(&mut h, &agent, "original");
    let first = read_nth_prompt_created(&h, 0);
    hold_events(
        &mut h,
        vec![EventSelector::Exact(
            tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
        )],
    );
    h.handle_provider_response_finished(response_continuation::partial_response(&first))
        .expect("partial");
    reject_next_semantic_admission(&h);
    pass(&mut h);
    assert!(h.has_pending_response_continuation(&cid));
    let partial = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree")
        .head()
        .expect("partial");
    h.publish_event_for_agent(
        &cid,
        None,
        Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
            discovery_context: None,
            agent_id: agent.clone(),
            text: "additional information".into(),
            inference_activation: true,
            message_class: Default::default(),
        }),
    );
    h.drain_capacity_rejected_idle_dispatches(&HashSet::from([cid]));
    pass(&mut h);
    let successor = read_nth_prompt_created(&h, 1);
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    let turn = tree
        .prompt_started(&first.agent_prompt_id)
        .expect("original")
        .outer_turn_id
        .clone();
    assert_eq!(
        tree.prompt_started(&successor.agent_prompt_id)
            .expect("successor")
            .outer_turn_id,
        turn
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    let checkpoint = records.iter().position(|r| matches!(&r.event, Event::AgentInferenceDispatchStarted(d) if d.activation_cut == tau_proto::AgentHead::Node(partial))).expect("later cut");
    h = restart_at(h, &temp, &agent, &records[..=checkpoint]);
    let retry = read_nth_prompt_created(&h, 0);
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    assert_eq!(
        tree.prompt_started(&retry.agent_prompt_id)
            .expect("retry")
            .outer_turn_id,
        turn
    );
    assert_eq!(tree.response_continuation_count(), 1);
}

#[test]
fn selected_status_challenge_live() {
    check_selected_challenge(16, None);
}

#[test]
fn selected_status_challenge_after_steer() {
    check_selected_challenge(
        16,
        Some(|event| matches!(event, Event::AgentPromptSteered(_))),
    );
}

#[test]
fn selected_status_challenge_after_checkpoint() {
    check_selected_challenge(
        16,
        Some(|event| matches!(event, Event::AgentInferenceDispatchStarted(_))),
    );
}

#[test]
fn selected_status_challenge_after_prompt_start() {
    check_selected_challenge(
        16,
        Some(|event| matches!(event, Event::AgentPromptStarted(_))),
    );
}

#[test]
fn selected_status_challenge_before_any_continue() {
    check_selected_challenge(
        0,
        Some(|event| matches!(event, Event::AgentPromptSteered(_))),
    );
}

/// The committed reminder keeps its successor in the same outer turn,
/// including when the candidate consumed the last allowed Continue.
fn selected_challenge(
    temp: &TempDir,
    count: usize,
) -> (
    Harness,
    AgentId,
    AgentPromptCreated,
    Vec<tau_core::PersistedAgentEvent>,
) {
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    h.install_internal_tool_handlers(vec![Arc::new(dispatch::RejectingStatusTool)]);
    let agent = start_with_continues(&mut h, count);
    let last = read_nth_prompt_created(&h, count);
    h.handle_provider_response_finished(dispatch::provider_text_response(
        &last.agent_prompt_id,
        agent.clone(),
        "candidate\ntau-status: working - Checking",
    ))
    .expect("candidate");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    assert!(records.iter().any(|r| matches!(&r.event, Event::ProviderResponseFinished(res)
        if res.agent_prompt_id == last.agent_prompt_id && res.final_status_disposition == FinalStatusDisposition::Challenged)));
    (h, agent, last, records)
}

fn check_selected_challenge(count: usize, cut: Option<fn(&Event) -> bool>) {
    let temp = TempDir::new().expect("temp");
    let (mut h, agent, last, records) = selected_challenge(&temp, count);
    let index = if let Some(select) = cut {
        let end = records.iter().rposition(|r| select(&r.event)).expect("cut");
        h = restart_at(h, &temp, &agent, &records[..=end]);
        0
    } else {
        count + 1
    };
    assert_challenge_successor(h, &agent, &last, index, count);
}

fn assert_challenge_successor(
    mut h: Harness,
    agent: &AgentId,
    last: &AgentPromptCreated,
    index: usize,
    count: usize,
) {
    let prompt = read_nth_prompt_created(&h, index);
    assert!(prompt_context_contains(
        &prompt,
        crate::harness::WORKING_FINAL_STATUS_REMINDER
    ));
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    assert_eq!(
        tree.prompt_started(&prompt.agent_prompt_id)
            .expect("successor")
            .outer_turn_id,
        tree.prompt_started(&last.agent_prompt_id)
            .expect("candidate")
            .outer_turn_id
    );
    if count == 0 {
        return;
    }
    h.handle_provider_response_finished(response_continuation::partial_response(&prompt))
        .expect("partial");
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        index + 1
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    assert!(
        records
            .iter()
            .any(|r| matches!(&r.event, Event::ProviderResponseFinished(res)
            if res.agent_prompt_id == prompt.agent_prompt_id
                && res.failure_kind == Some(tau_proto::ProviderFailureKind::RequestRejected)))
    );
}

fn cut_after_status_steer(temp: &TempDir) -> (AgentId, AgentPromptCreated, tau_core::NodeId) {
    let (mut h, agent, last, records) = selected_challenge(temp, 16);
    let end = records
        .iter()
        .rposition(|r| matches!(r.event, Event::AgentPromptSteered(_)))
        .expect("steer");
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("tree");
    let ancestor = records
        .iter()
        .rev()
        .find_map(|r| match &r.event {
            Event::ProviderResponseFinished(res)
                if res.stop_reason == tau_proto::ProviderStopReason::Continue =>
            {
                tree.assistant_response_node_for_durable_event_seq(r.seq)
            }
            _ => None,
        })
        .expect("last Continue");
    h.shutdown().expect("shutdown");
    drop(h);
    dispatch::interrupted_inference::install_agent_crash_cut(
        temp.path(),
        agent.as_str(),
        &records[..=end],
    );
    (agent, last, ancestor)
}

#[test]
fn selected_status_challenge_switch_before_checkpoint() {
    let temp = TempDir::new().expect("temp");
    let (agent, last, _) = cut_after_status_steer(&temp);
    let mut h = dispatch::interrupted_inference::resume_with_changed_model(temp.path());
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("events");
    let end = records.iter().rposition(|r| matches!(&r.event, Event::AgentInferenceDispatchStarted(d) if d.model == tau_proto::ModelId::from("other/model"))).expect("switched checkpoint");
    h.shutdown().expect("shutdown");
    drop(h);
    dispatch::interrupted_inference::install_agent_crash_cut(
        temp.path(),
        agent.as_str(),
        &records[..=end],
    );
    let h = dispatch::interrupted_inference::resume_with_changed_model(temp.path());
    assert_challenge_successor(h, &agent, &last, 0, 16);
}

#[test]
fn selected_status_challenge_departure_before_checkpoint() {
    let temp = TempDir::new().expect("temp");
    let (agent, _, ancestor) = cut_after_status_steer(&temp);
    let mut h = quiet_provider_harness_for_with_start_reason_storage_mode_and_hook(
        "s1",
        temp.path(),
        tau_proto::SessionStartReason::Resume,
        crate::HarnessStorageMode::Durable,
        Some(Box::new(|h| {
            for entry in h.extensions.entries.values_mut() {
                entry
                    .peer_capabilities
                    .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
            }
        })),
    )
    .expect("resume");
    assert_eq!(h.prompt_coordination.provider_admission.pending.len(), 1);
    navigate(&mut h, &agent, UiTreeNavigationTarget::Node(ancestor));
    assert!(h.prompt_coordination.provider_admission.pending.is_empty());
    for entry in h.extensions.entries.values_mut() {
        entry
            .peer_capabilities
            .remove(&tau_proto::PeerCapability::ProviderAttemptAdmission);
    }
    user(&mut h, &agent, "independent");
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(response_continuation::partial_response(&prompt))
        .expect("partial");
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
    assert_eq!(
        dispatch::event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
        1
    );
}
