use crate::harness::extensions as path_crate_harness_extensions;
use crate::{
    agent as path_crate_agent, event_log as path_crate_event_log, extension as path_crate_extension,
};

mod activity_leases;
mod agent_context;
mod custom_event;
mod internal_prompt;
mod metadata_request;
mod notice_request;
mod passive_context;
mod prompt_fragment;
pub(super) mod session_discovery;
mod start_agent;
mod terminal_output;
mod tool_lifecycle;
mod tool_progress;
mod tool_request;
mod tool_terminal;
mod ui_interaction;
mod ui_liveness;
mod watch_retirement;

use super::dispatch::{context_overflow_response, provider_text_response};
use super::*;
use crate::harness::gated_final::{FinalChallenge, GatedFinalDisposition};
use crate::harness::interception::{
    AgentPublishCompletion, OwnedPublication, OwnedPublicationBranch, OwnedPublicationRetryPolicy,
    RetainedAgentPublish,
};
use crate::harness::{PendingTool, assistant_text_from_output_items};

/// Construct one authenticated-provenance report for ordinary extension
/// publication.
fn extension_message_report(message_id: &str) -> Event {
    Event::MessageDeliveredReported(tau_proto::MessageDelivered::new(
        tau_proto::RawMessagePublisherId::new("configured-bridge"),
        tau_proto::MessageAgentTarget::new("invalid target"),
        tau_proto::MessageFactId::new(message_id),
        tau_proto::MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "hello",
    ))
}

/// Construct one provider model declaration with an observable context window.
fn provider_models_declaration(model: &str, context_window: u64) -> Event {
    Event::ProviderModelsDeclared(tau_proto::ProviderModelsDeclared {
        models: vec![tau_proto::ProviderModelInfo {
            id: model.into(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(context_window),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                tau_proto::NativeReasoningEffort::Medium,
            ]),
            verbosities: vec![tau_proto::Verbosity::Medium],
            thinking_summaries: vec![tau_proto::ThinkingSummary::Auto],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        }],
    })
}

/// A side-conversation result must wait for canonical admission, so a parked
/// response cannot expose an answer which persistence may still reject.
#[test]
fn side_conversation_terminal_completes_once_after_response_commits() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path().join("state")).expect("harness");
    h.config.selected_model = Some("test/model".into());
    let delegate_frames =
        connect_test_client(&mut h, "side-owner", tau_proto::ClientKind::External);
    h.handle_start_agent_request(
        &crate::test_connection_id("side-owner"),
        StartAgentRequest {
            trusted_internal_spans: Vec::new(),
            parent_agent: None,
            query_id: "q-intercepted-side".to_owned(),
            instruction: "answer briefly".to_owned(),
            role: None,
            input_stats: tau_proto::ToolUseStats::default(),
            tool_call_id: None,
            task_name: None,
        },
    )
    .expect("start side conversation");
    let side_cid = h
        .agent_runtime
        .agent_registry
        .agents
        .iter()
        .find_map(|(cid, agent)| {
            matches!(
                &agent.identity.originator,
                tau_proto::PromptOriginator::Extension { query_id, .. }
                    if query_id == "q-intercepted-side"
            )
            .then(|| cid.clone())
        })
        .expect("side conversation");
    let side_prompt_id = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&side_cid)
        .and_then(|agent| agent.dispatch.in_flight_prompt.clone())
        .expect("side prompt");
    let side_agent_id = durable_agent_id_for_conversation(&h, &side_cid);
    let interceptor = connect_test_tool(&mut h, "side-terminal-owner");
    h.handle_extension_event(
        "side-terminal-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register canonical-response interceptor");
    let mut response = provider_text_response(&side_prompt_id, side_agent_id, "delegated answer");
    response.originator = tau_proto::PromptOriginator::Extension {
        name: crate::test_extension_name("side-owner"),
        query_id: "q-intercepted-side".to_owned(),
    };

    h.handle_provider_response_finished(response)
        .expect("finish side conversation");

    assert!(matches!(
        intercepted_payload(&interceptor).0,
        Event::ProviderResponseFinished(_)
    ));
    let result_count = || {
        delegate_frames
            .lock()
            .expect("delegate frames")
            .iter()
            .filter(|routed| {
                matches!(
                    peel_inner_event(&routed.frame),
                    Some(Event::StartAgentResult(result))
                        if result.query_id == "q-intercepted-side"
                            && result.text == "delegated answer"
                )
            })
            .count()
    };
    assert_eq!(result_count(), 0);
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::ProviderResponseFinished(_)))
            .count(),
        0
    );

    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "side-terminal-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("reject canonical response admission");
    assert_eq!(result_count(), 0);
    h.retry_pending_agent_publish_completion(&side_cid);
    h.retry_pending_agent_publish_completion(&side_cid);

    assert_eq!(result_count(), 1, "commit must deliver exactly one result");
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::ProviderResponseFinished(_)))
            .count(),
        1
    );
    h.shutdown().expect("shutdown");
}

/// Clear the quiet fixture's startup model without adding declaration log
/// noise.
fn clear_interception_fixture_models(h: &mut Harness) {
    let provider_id = h
        .extension_connection_id("provider")
        .expect("quiet provider")
        .to_owned();
    h.set_provider_models(&crate::test_connection_id(&provider_id), Vec::new());
}

/// Unexpected watched-agent teardown must retain topology while its durable
/// lifecycle fact is parked in interception, then prune only after commit.
#[test]
fn watched_agent_retirement_waits_for_intercepted_lifecycle_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path().join("state")).expect("harness");
    let watched_cid = ensure_test_user_agent(&mut h);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watched_id = durable_agent_id_for_conversation(&h, &watched_cid);
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid);
    h.set_agent_watch(
        watcher_id.as_str(),
        watched_id.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let interceptor = connect_test_tool(&mut h, "watch-retirement-owner");
    h.handle_extension_event(
        "watch-retirement-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.remove_agent(&watched_cid);
    let intercepted = intercepted_payload(&interceptor);
    assert!(matches!(
        intercepted.0,
        Event::AgentMessageReceived(ref message)
            if message.kind == tau_proto::AgentMessageKind::WatchLifecycle
                && message.message.body().is_empty()
    ));
    assert!(
        h.watchers_for_agent(watched_id.as_str())
            .iter()
            .any(|id| id == watcher_id.as_str())
    );
    assert!(
        h.agent_runtime
            .agent_watch
            .pending_retirements
            .contains_key(watched_id.as_str())
    );

    h.handle_extension_event(
        "watch-retirement-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release lifecycle");
    assert!(
        !h.agent_runtime
            .agent_watch
            .pending_retirements
            .contains_key(watched_id.as_str()),
        "barrier remained after committed lifecycle: {:?}",
        h.agent_runtime
            .agent_watch
            .pending_retirements
            .keys()
            .collect::<Vec<_>>()
    );
    assert!(h.watchers_for_agent(watched_id.as_str()).is_empty());
    assert_eq!(
        session_agent_message_received_events(&h)
            .into_iter()
            .filter(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchLifecycle
                    && message.sender_id == watched_id
                    && message.recipient_id == watcher_id
                    && message.message.body().is_empty()
            })
            .count(),
        1
    );
    h.shutdown().expect("shutdown");
}

/// Unloading a watcher whose lifecycle receive is parked must fail that barrier
/// entry before draining interception, so target topology cannot remain
/// pending.
#[test]
fn unloading_watcher_settles_intercepted_lifecycle_as_failed() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path().join("state")).expect("harness");
    let watched_cid = ensure_test_user_agent(&mut h);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watched_id = durable_agent_id_for_conversation(&h, &watched_cid);
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid);
    h.set_agent_watch(
        watcher_id.as_str(),
        watched_id.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let interceptor = connect_test_tool(&mut h, "watch-retirement-cancel-owner");
    h.handle_extension_event(
        "watch-retirement-cancel-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.remove_agent(&watched_cid);
    let intercepted = intercepted_payload(&interceptor);
    assert!(matches!(
        intercepted.0,
        Event::AgentMessageReceived(ref message)
            if message.kind == tau_proto::AgentMessageKind::WatchLifecycle
                && message.recipient_id == watcher_id
    ));
    assert!(
        h.agent_runtime
            .agent_watch
            .pending_retirements
            .contains_key(watched_id.as_str())
    );

    h.remove_agent(&watcher_cid);

    assert!(
        !h.agent_runtime
            .agent_watch
            .pending_retirements
            .contains_key(watched_id.as_str())
    );
    assert!(h.watchers_for_agent(watched_id.as_str()).is_empty());
    assert_eq!(
        session_agent_message_received_events(&h)
            .into_iter()
            .filter(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchLifecycle
                    && message.sender_id == watched_id
                    && message.recipient_id == watcher_id
            })
            .count(),
        0,
        "canceled lifecycle receive must not be claimed as durable"
    );
    h.shutdown().expect("shutdown");
}

/// A Working-gated final cannot be dropped after interception; its reminder
/// starts only after the candidate commits.
#[test]
fn challenged_working_final_drop_is_overridden_until_post_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path().join("state")).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "intercepted final".to_owned(),
        )
        .expect("valid Working report"),
    )
    .expect("accept Working");
    let prompt_id =
        tau_proto::AgentPromptId::parse("working-final-drop").expect("known-safe prompt id");
    seed_agent_thinking(&mut h, &cid, prompt_id.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    let interceptor = connect_test_tool(&mut h, "working-final-drop-owner");
    h.handle_extension_event(
        "working-final-drop-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_provider_response_finished(provider_text_response(&prompt_id, agent_id, "candidate"))
        .expect("park candidate");
    let _ = intercepted_payload(&interceptor);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );

    h.handle_extension_event(
        "working-final-drop-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop is overridden");
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::AgentThinking { .. }
    ));
    h.shutdown().expect("shutdown");
}

/// Ordinary tool-call dispatch must wait for canonical admission, then dispatch
/// the normalized call exactly once rather than executing an uncommitted call.
#[test]
fn intercepted_tool_call_response_dispatches_once_after_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path().join("state")).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let prompt_id =
        tau_proto::AgentPromptId::parse("intercepted-eager-tool").expect("known-safe prompt id");
    seed_agent_thinking(&mut h, &cid, prompt_id.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    let interceptor = connect_test_tool(&mut h, "eager-tool-response-owner");
    h.handle_extension_event(
        "eager-tool-response-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let call_id = ToolCallId::from("call-intercepted-eager");
    let mut response = provider_text_response(&prompt_id, agent_id, "");
    response.output_items = vec![ContextItem::ToolCall(ToolCallItem {
        call_id: call_id.clone(),
        name: ToolName::new("read"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("path".to_owned()),
            CborValue::Text("/nonexistent/intercepted-eager-tool".to_owned()),
        )]),
        raw_arguments_json: None,
        responses_envelope: None,
    })];
    response.stop_reason = tau_proto::ProviderStopReason::ToolCalls;

    h.handle_provider_response_finished(response)
        .expect("park canonical response");
    let (candidate, _) = intercepted_payload(&interceptor);
    assert!(matches!(
        candidate,
        Event::ProviderResponseFinished(ref response)
            if response.agent_prompt_id == prompt_id
    ));
    assert!(
        !event_log_events(&h).iter().any(|event| matches!(
            event,
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == prompt_id
        )),
        "parked response must remain uncommitted"
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&call_id),
        "uncommitted call must not register for execution"
    );
    assert!(
        !h.tool_routing.tool_runtime.tool_turn.is_in_flight(&call_id),
        "ordinary tool dispatch must wait for commit"
    );
    assert_eq!(h.tool_routing.tool_runtime.tool_turn.in_flight_len(), 0);

    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "eager-tool-response-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("reject parked response admission");
    assert!(!h.tool_routing.tool_runtime.tool_turn.is_in_flight(&call_id));
    h.retry_pending_agent_publish_completion(&cid);
    h.retry_pending_agent_publish_completion(&cid);
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == prompt_id
            ))
            .count(),
        1
    );
    assert!(h.tool_routing.tool_runtime.tool_turn.is_in_flight(&call_id));
    assert_eq!(
        h.tool_routing.tool_runtime.tool_turn.in_flight_len(),
        1,
        "committing the response must not dispatch the call twice"
    );
}

/// A delayed interceptor release cannot append a Root-owned Working final below
/// a child selected while the provider response was parked.
#[test]
fn delayed_working_final_release_retains_exact_root_parent() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path().join("state")).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.publish_for_agent(
        &cid,
        Event::ProviderResponseFinished(provider_text_response(
            &tau_proto::AgentPromptId::parse("delayed-parent-child").expect("known-safe prompt id"),
            agent_id.clone(),
            "pre-existing child",
        )),
    );
    let child = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("pre-existing child");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .head = None;
    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "delayed parent".to_owned(),
        )
        .expect("valid report"),
    )
    .expect("working");
    let prompt_id =
        tau_proto::AgentPromptId::parse("delayed-parent-final").expect("known-safe prompt id");
    seed_agent_thinking(&mut h, &cid, prompt_id.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    let interceptor = connect_test_tool(&mut h, "delayed-parent-owner");
    h.handle_extension_event(
        "delayed-parent-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.handle_provider_response_finished(provider_text_response(&prompt_id, agent_id, "candidate"))
        .expect("park candidate");
    let (parked, _) = intercepted_payload(&interceptor);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .head = Some(child);
    h.handle_extension_event(
        "delayed-parent-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(parked))),
        })),
    )
    .expect("release candidate");

    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::ProviderResponseFinished(_)))
            .count(),
        1,
        "the parked candidate must not commit below the selected child"
    );
    h.shutdown().expect("shutdown");
}

/// A second navigation can block admission without changing where the
/// marked response must fold once its admitted branch is selected again.
#[test]
fn double_navigation_preserves_retained_response_fold_parent() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let root = tau_proto::AgentHead::Root;
    let move_head = |h: &mut Harness, head| {
        h.publish_for_agent(
            &cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: agent_id.clone(),
                head,
            }),
        );
    };
    let session_id = h.session_runtime.current_session_id.clone();
    append_user_message_via_event(
        &mut h,
        session_id.as_str(),
        "sibling branch with no inference",
    );
    let sibling = h.selected_head_for_agent(&cid).expect("sibling head");
    assert_ne!(sibling, root);
    move_head(&mut h, root);
    h.dispatch_prompt_for_agent(&cid, "start inference on another branch".to_owned())
        .expect("dispatch inference");
    let prompt_id = read_nth_prompt_created(&h, 0).agent_prompt_id;
    let through = default_agent_tree(&h)
        .marked_inference_through(&prompt_id)
        .expect("live marked dispatch");
    assert_ne!(through, sibling);
    assert_ne!(through, root);

    move_head(&mut h, sibling);
    let interceptor = connect_test_tool(&mut h, "double-navigation");
    h.handle_extension_event(
        "double-navigation",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::AGENT_HEAD_MOVED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register head move interceptor");
    move_head(&mut h, root);
    assert!(matches!(
        intercepted_payload(&interceptor).0,
        Event::AgentHeadMoved(moved) if moved.head == root
    ));
    assert_eq!(h.selected_head_for_agent(&cid), Some(sibling));
    h.handle_provider_response_finished(provider_text_response(
        &prompt_id,
        agent_id.clone(),
        "ordinary answer",
    ))
    .expect("prepare response behind the second move");
    h.handle_extension_event(
        "double-navigation",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit second move before response admission");
    assert_eq!(h.selected_head_for_agent(&cid), Some(root));

    let matching_responses = |h: &Harness| {
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("agent journal")
            .into_iter()
            .filter(|record| {
                matches!(
                    &record.event,
                    Event::ProviderResponseFinished(response) if response.agent_prompt_id == prompt_id
                )
            })
            .collect::<Vec<_>>()
    };
    assert!(matching_responses(&h).is_empty());

    for head in [through, sibling] {
        interceptor.lock().expect("interceptor frames").clear();
        move_head(&mut h, head);
        assert!(matches!(
            intercepted_payload(&interceptor).0,
            Event::AgentHeadMoved(moved) if moved.head == head
        ));
        h.handle_extension_event(
            "double-navigation",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("reselect branch");
        if head == through {
            assert!(
                matching_responses(&h).is_empty(),
                "selecting the fold parent alone must not admit the retained response"
            );
        }
    }

    let records = matching_responses(&h);
    assert_eq!(
        records.len(),
        1,
        "reselecting the batch branch must commit once"
    );
    assert_eq!(
        records[0].parent,
        tau_core::AgentEventParent::from_head(through)
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    let live_nodes = default_agent_tree(&h)
        .nodes()
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    h.shutdown().expect("flush journal");
    let mut replay = AgentStore::open_fixture(state_dir.join("agents")).expect("cold agent store");
    let replayed = replay
        .load_agent(agent_id.as_str())
        .expect("replay journal")
        .expect("agent tree");
    assert!(replayed.nodes().iter().eq(&live_nodes));
    assert_eq!(replayed.marked_inference_through(&prompt_id), None);
}

/// Append failure retains the exact challenged response owner without queuing a
/// reminder, and ordinary extension progress retries it after storage recovers.
#[test]
fn challenged_working_final_append_failure_retains_retry_owner() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = echo_harness(&state_dir).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "append retry".to_owned(),
        )
        .expect("valid report"),
    )
    .expect("working");
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.publish_for_agent(
        &cid,
        Event::ProviderResponseFinished(provider_text_response(
            &tau_proto::AgentPromptId::parse("working-final-prelude")
                .expect("known-safe prompt id"),
            agent_id.clone(),
            "owning branch",
        )),
    );
    let prompt_id =
        tau_proto::AgentPromptId::parse("working-final-append").expect("known-safe prompt id");
    seed_agent_thinking(&mut h, &cid, prompt_id.as_str());
    let owning_head = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .map(tau_proto::AgentHead::Node)
        .unwrap_or(tau_proto::AgentHead::Root);
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    let interceptor = connect_test_tool(&mut h, "working-final-append-owner");
    h.handle_extension_event(
        "working-final-append-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_provider_response_finished(provider_text_response(
        &prompt_id,
        agent_id.clone(),
        "candidate",
    ))
    .expect("park candidate");
    let (parked, _) = intercepted_payload(&interceptor);
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "working-final-append-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(parked))),
        })),
    )
    .expect("release into append failure");
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    let retained = h
        .prompt_coordination
        .prompt_runtime
        .pending_publish_completions
        .get(&cid)
        .expect("retained final-status completion");
    assert!(matches!(
        retained,
        RetainedAgentPublish {
            publication: Some(publication),
            completion: AgentPublishCompletion::GatedFinal {
                response_trailers,
                batch_parent,
                disposition: GatedFinalDisposition::Challenge { .. },
                ..
            },
        } if response_trailers.is_empty() && *batch_parent == owning_head
            && publication.semantic_parent
                == tau_core::AgentEventParent::from_head(owning_head)
            && matches!(
                publication.owning_branch,
                OwnedPublicationBranch::Exact(owner) if owner == owning_head
            )
            && matches!(
                publication.retry_policy,
                OwnedPublicationRetryPolicy::ApprovedEventWithoutInterception
            )
            && matches!(
                publication.approved_event.as_ref(),
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == prompt_id
                        && assistant_text_from_output_items(&response.output_items).as_deref()
                            == Some("candidate")
            )
    ));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .head = None;
    h.handle_extension_event(
        "working-final-append-owner",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: Vec::new(),
        })),
    )
    .expect("off-branch runtime progress");
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .get(&cid)
            .is_some_and(|entry| entry.owns_provider_terminal(&prompt_id)),
        "off-branch progress must retain the original response"
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .head = owning_head.as_option();
    h.handle_extension_event(
        "working-final-append-owner",
        TestProtocolItem::Message(TestMessage::ConfigError(tau_proto::ConfigError {
            message: "progress probe".to_owned(),
        })),
    )
    .expect("owning-branch runtime progress retries retained append");
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::AgentThinking { .. }
    ));
    h.shutdown().expect("shutdown");
}

/// A watched ordinary final projects no response before its exact durable
/// append commits, including while interception parks it and when that append
/// fails.
#[test]
fn ordinary_final_append_failure_does_not_project_watch_response() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = echo_harness(&state_dir).expect("harness");
    let watched_cid = ensure_test_user_agent(&mut h);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watched_id = durable_agent_id_for_conversation(&h, &watched_cid);
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid);
    finish_test_agent_context_wait(&mut h, &watcher_id);
    h.set_agent_watch(
        watcher_id.as_str(),
        watched_id.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let prompt_id =
        tau_proto::AgentPromptId::parse("ordinary-final-append").expect("known-safe prompt id");
    seed_agent_thinking(&mut h, &watched_cid, prompt_id.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), watched_cid.clone());
    let interceptor = connect_test_tool(&mut h, "ordinary-final-append-owner");
    h.handle_extension_event(
        "ordinary-final-append-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_provider_response_finished(provider_text_response(
        &prompt_id,
        watched_id.clone(),
        "must await commit",
    ))
    .expect("park ordinary final");
    let (parked, _) = intercepted_payload(&interceptor);
    let watch_response_count = |h: &Harness| {
        session_agent_message_received_events(h)
            .iter()
            .filter(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchResponse
                    && message.sender_id == watched_id
                    && message.recipient_id == watcher_id
            })
            .count()
    };
    assert_eq!(watch_response_count(&h), 0, "parked final must not fan out");

    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "ordinary-final-append-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(parked))),
        })),
    )
    .expect("release into append failure");
    assert_eq!(
        watch_response_count(&h),
        0,
        "append failure must not fan out"
    );

    h.shutdown().expect("shutdown");
}

/// A canonical-submission append failure occurs after create admission, so it
/// must terminate the correlated initial prompt instead of retracting creation
/// or leaving the one-shot client waiting.
#[test]
fn initial_prompt_submission_append_failure_publishes_correlated_terminal() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = echo_harness(&state_dir).expect("harness");
    connect_test_client(&mut h, "initial-prompt-ui", tau_proto::ClientKind::Ui);
    let interceptor = connect_test_tool(&mut h, "initial-prompt-append-owner");
    h.handle_extension_event(
        "initial-prompt-append-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.handle_ui_create_agent_from(
        &crate::test_connection_id("initial-prompt-ui"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "create-append-failure".to_owned(),
            session_id: h.session_runtime.current_session_id.clone(),
            role: "engineer".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some("hello".to_owned()),
            literal: false,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("prompt-append-failure".to_owned()),
            parent_agent: None,
            ephemeral: false,
        },
    )
    .expect("create agent");
    let (parked, _) = intercepted_payload(&interceptor);
    let agent_id = h
        .agent_runtime
        .agent_registry
        .agents
        .values()
        .find_map(|agent| agent.identity.agent_id.as_deref())
        .map(crate::parse_agent_id)
        .expect("created agent id");
    reject_next_semantic_admission(&h);

    h.handle_extension_event(
        "initial-prompt-append-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(parked))),
        })),
    )
    .expect("release into append failure");

    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::AgentPromptFailed(failed)
            if failed.request_id == "create-append-failure"
                && failed.agent_id == agent_id
                && failed.ctx_id == "prompt-append-failure"
                && failed.stage == tau_proto::AgentPromptFailureStage::Submission
    )));
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );

    h.shutdown().expect("shutdown");
}

/// Retained Working finals require the exact captured parent: Root does not
/// admit a later child, and a captured node does not admit a later descendant.
#[test]
fn retained_working_final_rejects_root_and_descendant_head_drift() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path().join("state")).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);

    let make_completion = |batch_parent, suffix: &str| RetainedAgentPublish {
        completion: AgentPublishCompletion::GatedFinal {
            response_trailers: Vec::new(),
            trailer_admission: None,
            cancellation: Some(Default::default()),
            batch_parent,
            disposition: GatedFinalDisposition::Challenge {
                challenge: FinalChallenge {
                    status: true,
                    replies: Vec::new(),
                },
            },
        },
        publication: Some(OwnedPublication {
            approved_event: Box::new(Event::ProviderResponseFinished(provider_text_response(
                &tau_proto::AgentPromptId::parse(format!("retry-{suffix}"))
                    .expect("known-safe prompt id"),
                agent_id.clone(),
                "candidate",
            ))),
            semantic_parent: tau_core::AgentEventParent::from_head(batch_parent),
            owning_branch: OwnedPublicationBranch::Exact(batch_parent),
            retry_policy: OwnedPublicationRetryPolicy::ApprovedEventWithoutInterception,
        }),
    };
    let publish_child = |h: &mut Harness, suffix: &str| {
        h.publish_for_agent(
            &cid,
            Event::ProviderResponseFinished(provider_text_response(
                &tau_proto::AgentPromptId::parse(format!("child-{suffix}"))
                    .expect("known-safe prompt id"),
                agent_id.clone(),
                suffix,
            )),
        );
    };

    assert_eq!(
        h.selected_head_for_agent(&cid),
        Some(tau_proto::AgentHead::Root)
    );
    h.prompt_coordination
        .prompt_runtime
        .pending_publish_completions
        .insert(
            cid.clone(),
            make_completion(tau_proto::AgentHead::Root, "root"),
        );
    publish_child(&mut h, "after-root");
    h.retry_pending_agent_publish_completion(&cid);
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );

    h.prompt_coordination
        .prompt_runtime
        .pending_publish_completions
        .remove(&cid);
    let captured = h.selected_head_for_agent(&cid).expect("captured child");
    h.prompt_coordination
        .prompt_runtime
        .pending_publish_completions
        .insert(cid.clone(), make_completion(captured, "descendant"));
    publish_child(&mut h, "later-descendant");
    h.retry_pending_agent_publish_completion(&cid);
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    h.shutdown().expect("shutdown");
}

/// Collect committed model declaration/state events with their delivery source.
fn committed_provider_model_events(h: &Harness) -> Vec<(Option<tau_proto::ConnectionId>, Event)> {
    let mut events = Vec::new();
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        let relevant = match &entry.event {
            Event::ProviderModelsDeclared(_) => entry.source.as_deref() == Some("model-provider"),
            Event::ProviderModelsUpdated(update) => update
                .models
                .iter()
                .any(|model| model.id.provider.as_str() == "declared"),
            _ => false,
        };
        if relevant {
            events.push((entry.source, entry.event));
        }
    }
    events
}

/// A model declaration enters exact interception and a drop prevents every
/// downstream model-state effect.
#[test]
fn dropping_provider_model_declaration_prevents_canonical_state() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    clear_interception_fixture_models(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "configured-provider",
        tau_proto::ClientKind::Provider,
    );
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_MODELS_DECLARED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/dropped", 1),
        Some(false),
    )
    .expect("declare models");
    assert!(matches!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| &pending.event),
        Some(Event::ProviderModelsDeclared(_))
    ));
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop declaration");

    let model: tau_proto::ModelId = "declared/dropped".into();
    assert!(!h.provider_runtime.model_routes.contains_key(&model));
    assert!(committed_provider_model_events(&h).is_empty());
}

/// Same-name declaration replacement drives canonicalization from the committed
/// payload, preserving declaration-before-state order and immutable sources.
#[test]
fn replaced_provider_model_declaration_drives_canonical_state() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    clear_interception_fixture_models(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "configured-provider",
        tau_proto::ClientKind::Provider,
    );
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_MODELS_DECLARED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/original", 1),
        Some(false),
    )
    .expect("declare models");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(provider_models_declaration(
                "declared/replacement",
                2,
            )))),
        })),
    )
    .expect("replace declaration");

    let events = committed_provider_model_events(&h);
    assert!(matches!(
        events.as_slice(),
        [
            (Some(declaration_source), Event::ProviderModelsDeclared(declaration)),
            (Some(canonical_source), Event::ProviderModelsUpdated(canonical)),
        ] if declaration_source == "model-provider"
            && canonical_source == HARNESS_CONNECTION_ID
            && declaration.models[0].id.to_string() == "declared/replacement"
            && canonical.models[0].id.to_string() == "declared/replacement"
    ));
    let replacement: tau_proto::ModelId = "declared/replacement".into();
    let original: tau_proto::ModelId = "declared/original".into();
    assert_eq!(
        h.provider_runtime
            .model_routes
            .get(&replacement)
            .map(tau_proto::ConnectionId::as_str),
        Some("model-provider")
    );
    assert!(!h.provider_runtime.model_routes.contains_key(&original));
}

/// A provider-prefix interceptor sees both the declaration and canonical state;
/// it may mutate the declaration but cannot rewrite or drop canonical state.
#[test]
fn provider_prefix_interception_protects_canonical_model_state() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    clear_interception_fixture_models(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "configured-provider",
        tau_proto::ClientKind::Provider,
    );
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Prefix("provider".to_owned())],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/protected", 10),
        Some(false),
    )
    .expect("declare models");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit declaration");
    assert!(matches!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| &pending.event),
        Some(Event::ProviderModelsUpdated(_))
    ));
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(Event::ProviderModelsUpdated(
                tau_proto::ProviderModelsUpdated {
                    publisher_extension_id: tau_proto::ExtensionName::parse("configured-provider")
                        .expect("test extension name must satisfy the identifier grammar"),
                    models: Vec::new(),
                },
            )))),
        })),
    )
    .expect("reject canonical rewrite");

    let model: tau_proto::ModelId = "declared/protected".into();
    assert!(h.provider_runtime.model_routes.contains_key(&model));
    assert!(matches!(
        committed_provider_model_events(&h).as_slice(),
        [
            (_, Event::ProviderModelsDeclared(_)),
            (_, Event::ProviderModelsUpdated(update)),
        ] if update.models[0].id == model
    ));

    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/drop-protected", 20),
        Some(false),
    )
    .expect("declare replacement models");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit replacement declaration");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("canonical drop is overridden");
    let replacement: tau_proto::ModelId = "declared/drop-protected".into();
    assert!(h.provider_runtime.model_routes.contains_key(&replacement));
}

/// Provider declaration diagnostics are harness-authored protected facts, so a
/// provider-prefix interceptor must not spoof their publisher, model, or
/// issues.
#[test]
fn provider_prefix_interception_cannot_rewrite_declaration_diagnostic() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    clear_interception_fixture_models(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "configured-provider",
        tau_proto::ClientKind::Provider,
    );
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Prefix("provider".to_owned())],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/invalid", 0),
        Some(false),
    )
    .expect("declare invalid model");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit declaration");
    assert!(matches!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| &pending.event),
        Some(Event::ProviderModelDeclarationDiagnostic(_))
    ));

    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(
                Event::ProviderModelDeclarationDiagnostic(
                    tau_proto::ProviderModelDeclarationDiagnostic {
                        publisher_extension_id: tau_proto::ExtensionName::parse("spoofed-provider")
                            .expect("extension name"),
                        model: "spoofed/model".into(),
                        issues: vec![
                            tau_proto::ProviderModelDeclarationIssue::StandaloneMetadataUnsupported,
                        ],
                    },
                ),
            ))),
        })),
    )
    .expect("reject diagnostic rewrite");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit empty canonical snapshot");

    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::ProviderModelDeclarationDiagnostic(diagnostic)
            if diagnostic.publisher_extension_id.as_str() == "configured-provider"
                && diagnostic.model == "declared/invalid".into()
                && diagnostic.issues
                    == [tau_proto::ProviderModelDeclarationIssue::ContextWindowZero]
    )));
    assert!(!event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::ProviderModelDeclarationDiagnostic(diagnostic)
            if diagnostic.publisher_extension_id.as_str() == "spoofed-provider"
    )));
}

/// Disconnecting after a canonical update enters interception rewrites that
/// must-pass snapshot to the provider's empty terminal state.
#[test]
fn provider_disconnect_rewrites_parked_canonical_state_to_empty() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    clear_interception_fixture_models(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "configured-provider",
        tau_proto::ClientKind::Provider,
    );
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Prefix("provider".to_owned())],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/disconnected", 10),
        Some(false),
    )
    .expect("declare models");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit declaration");
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|pending| &pending.event),
        Some(Event::ProviderModelsUpdated(update)) if !update.models.is_empty()
    ));
    let model: tau_proto::ModelId = "declared/disconnected".into();
    assert!(h.provider_runtime.model_routes.contains_key(&model));

    h.handle_disconnect(&crate::test_connection_id("model-provider"));
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|pending| &pending.event),
        Some(Event::ProviderModelsUpdated(update))
            if update.publisher_extension_id.as_str() == "configured-provider"
                && update.models.is_empty()
    ));
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit corrected canonical state");

    assert!(!h.provider_runtime.model_routes.contains_key(&model));
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::ProviderModelsUpdated(update)
            if update.publisher_extension_id.as_str() == "configured-provider"
                && update.models.is_empty()
    )));
}

/// A parked declaration retains its admitted source envelope, but disconnect
/// cleanup and extension-generation replacement prevent it from recreating a
/// stale provider route.
#[test]
fn parked_provider_declaration_cannot_mutate_replacement_generation() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    clear_interception_fixture_models(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "original-provider",
        tau_proto::ClientKind::Provider,
    );
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_MODELS_DECLARED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/stale", 1),
        Some(false),
    )
    .expect("park declaration");

    h.handle_disconnect(&crate::test_connection_id("model-provider"));
    h.extensions.entries.remove("model-provider");
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "replacement-provider",
        tau_proto::ClientKind::Provider,
    );
    h.extensions
        .entries
        .get_mut("model-provider")
        .expect("replacement provider")
        .instance_id = 43.into();
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit old declaration");

    let events = committed_provider_model_events(&h);
    assert!(matches!(
        events.as_slice(),
        [(Some(source), Event::ProviderModelsDeclared(_))]
            if source == "model-provider"
    ));
    let stale: tau_proto::ModelId = "declared/stale".into();
    assert!(!h.provider_runtime.model_routes.contains_key(&stale));
}

/// An old generation's dropped declaration cannot release the activation
/// reservation or pending count owned by a handshaking replacement that
/// reuses the same synthetic connection id.
#[test]
fn parked_old_generation_drop_cannot_activate_same_id_replacement() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    clear_interception_fixture_models(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "original-provider",
        tau_proto::ClientKind::Provider,
    );
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_MODELS_DECLARED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/old-generation", 1),
        Some(false),
    )
    .expect("park old declaration");

    h.handle_disconnect(&crate::test_connection_id("model-provider"));
    h.extensions.entries.remove("model-provider");
    connect_ready_configured_extension(
        &mut h,
        "model-provider",
        "replacement-provider",
        tau_proto::ClientKind::Provider,
    );
    let replacement = h
        .extensions
        .entries
        .get_mut("model-provider")
        .expect("replacement provider");
    replacement.instance_id = 43.into();
    replacement.state = path_crate_extension::ExtensionState::Handshaking;
    h.extensions.activation_staging.insert(
        crate::test_connection_id("model-provider"),
        path_crate_harness_extensions::ExtensionActivationStage::default(),
    );
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("model-provider"),
        provider_models_declaration("declared/new-generation", 2),
        Some(false),
    )
    .expect("queue replacement declaration");
    h.handle_extension_message(
        &crate::test_connection_id("model-provider"),
        TestMessage::Ready(tau_proto::Ready { message: None }),
    )
    .expect("replacement ready waits");

    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop old declaration");
    assert_eq!(
        h.extensions.entries["model-provider"].state,
        crate::extension::ExtensionState::Handshaking
    );
    assert_eq!(
        h.extensions
            .pending_provider_model_declarations
            .get("model-provider"),
        Some(&1)
    );
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|pending| &pending.event),
        Some(Event::ProviderModelsDeclared(update))
            if update.models[0].id.to_string() == "declared/new-generation"
    ));

    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit replacement declaration");
    let model: tau_proto::ModelId = "declared/new-generation".into();
    assert_eq!(
        h.extensions.entries["model-provider"].state,
        crate::extension::ExtensionState::Ready
    );
    assert_eq!(
        h.provider_runtime
            .model_routes
            .get(&model)
            .map(tau_proto::ConnectionId::as_str),
        Some("model-provider")
    );
}

/// Assert one report selector sees the report before downstream
/// canonicalization.
fn assert_message_report_is_intercepted(selector: EventSelector, intercepts_canonical: bool) {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let interceptor_sink = connect_test_tool(&mut h, "message-interceptor");
    h.handle_extension_event(
        "message-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![selector],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    connect_ready_message_publisher(&mut h, "bridge-connection", "configured-bridge");

    let mut report = extension_message_report("m1");
    if intercepts_canonical && let Event::MessageDeliveredReported(payload) = &mut report {
        payload.agent_id = tau_proto::MessageAgentTarget::new("cold-missing");
    }
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("bridge-connection"),
        report,
        Some(false),
    )
    .expect("message report intake");

    assert!(h.runtime_io.publication.pending_intercept.is_some());
    assert!(
        interceptor_sink
            .lock()
            .expect("interceptor sink")
            .iter()
            .any(|frame| matches!(
                &frame.frame,
                HarnessOutputMessage::InterceptRequest(request)
                    if matches!(request.event.as_ref(), Event::MessageDeliveredReported(_))
            )),
        "message report must enter ordinary interception"
    );
    assert!(
        h.session_runtime
            .store
            .session_events("s1")
            .expect("fallback records")
            .is_empty(),
        "canonical fact must wait for report commit"
    );
    h.handle_extension_event(
        "message-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit report");
    if intercepts_canonical {
        assert!(h.runtime_io.publication.pending_intercept.is_none());
        h.settle_message_probes(Instant::now() + Duration::from_secs(5));
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        h.handle_extension_event(
            "message-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Drop,
            })),
        )
        .expect("protected canonical fact survives drop");
    }
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    let records = h
        .session_runtime
        .store
        .session_events("s1")
        .expect("fallback records");
    assert_eq!(records.len(), 1);
    assert!(matches!(
        &records[0].event,
        Event::MessageDelivered(fact)
            if fact.publisher_extension_id.as_str() == "configured-bridge"
                && fact.message_id.as_str() == "m1"
    ));
}

/// An exact report selector runs before downstream canonicalization.
#[test]
fn message_report_enters_exact_interception() {
    assert_message_report_is_intercepted(
        EventSelector::Exact(tau_proto::EventName::MESSAGE_DELIVERED_REPORTED),
        false,
    );
}

/// A message-prefix interceptor sees both the report and protected canonical
/// fact.
#[test]
fn message_report_and_canonical_fact_enter_prefix_interception() {
    assert_message_report_is_intercepted(EventSelector::Prefix("message".to_owned()), true);
}

/// Dropping a mutable bridge report prevents downstream canonical publication.
#[test]
fn dropping_message_report_produces_no_canonical_fact() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_message_publisher(&mut h, "bridge", "configured-bridge");
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED_REPORTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("bridge"),
        extension_message_report("original"),
        Some(false),
    )
    .expect("report");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop report");
    assert!(
        h.session_runtime
            .store
            .session_events("s1")
            .expect("journal")
            .is_empty()
    );
    assert!(event_log_events(&h).iter().all(|event| {
        !matches!(
            event,
            Event::MessageDelivered(_) | Event::MessageDeliveredReported(_)
        )
    }));
}

/// Downstream canonicalization consumes the committed same-name replacement,
/// not the pre-interception report.
#[test]
fn replacing_message_report_canonicalizes_replacement() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_message_publisher(&mut h, "bridge", "configured-bridge");
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED_REPORTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("bridge"),
        extension_message_report("original"),
        Some(false),
    )
    .expect("report");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(extension_message_report("replacement")))),
        })),
    )
    .expect("replace report");
    assert!(matches!(
        h.session_runtime.store.session_events("s1").expect("journal").as_slice(),
        [tau_core::PersistedSessionEvent {
            event: Event::MessageDelivered(fact),
            ..
        }] if fact.message_id.as_str() == "replacement"
            && fact.publisher_extension_id.as_str() == "configured-bridge"
    ));
}

/// Authenticated publisher identity survives bridge disconnect while the report
/// is parked in interception.
#[test]
fn parked_message_report_survives_bridge_disconnect() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_message_publisher(&mut h, "bridge", "configured-bridge");
    connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::MESSAGE_DELIVERED_REPORTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("bridge"),
        extension_message_report("m1"),
        Some(false),
    )
    .expect("report");
    h.handle_disconnect(&crate::test_connection_id("bridge"));
    // Supervised replacement removes the disconnected entry before installing
    // its successor connection.
    h.extensions.entries.remove("bridge");
    assert!(!h.extensions.entries.contains_key("bridge"));
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass report");
    assert!(matches!(
        h.session_runtime.store.session_events("s1").expect("journal").as_slice(),
        [tau_core::PersistedSessionEvent {
            source: Some(source),
            event: Event::MessageDelivered(fact),
            ..
        }] if source.connection_id().is_some_and(|source| {
            source == crate::harness::harness_connection_id()
        })
            && fact.publisher_extension_id.as_str() == "configured-bridge"
    ));
}

/// A report arriving behind an unrelated intercepted publish retains FIFO order
/// before downstream canonical publication.
#[test]
fn message_report_preserves_deferred_publish_fifo() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let interceptor = connect_test_tool(&mut h, "draft-interceptor");
    h.handle_extension_event(
        "draft-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    connect_ready_message_publisher(&mut h, "bridge-connection", "configured-bridge");
    let observer = connect_test_client(&mut h, "fifo-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "fifo-ui",
        TestProtocolItem::Message(subscribe_history_and_live(vec![
            EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT),
            EventSelector::Exact(tau_proto::EventName::MESSAGE_DELIVERED),
        ])),
    )
    .expect("subscribe observer");
    h.publish_event(None, draft_event("held"));
    assert!(h.runtime_io.publication.pending_intercept.is_some());

    h.handle_extension_event_inner_with_persist(
        &crate::test_connection_id("bridge-connection"),
        extension_message_report("m1"),
        Some(false),
    )
    .expect("queue message report");
    assert!(
        h.session_runtime
            .store
            .session_events("s1")
            .expect("fallback records")
            .is_empty()
    );

    h.handle_extension_event(
        "draft-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release intercepted publish");

    assert_eq!(
        h.session_runtime
            .store
            .session_events("s1")
            .expect("fallback records")
            .len(),
        1
    );
    assert!(
        interceptor
            .lock()
            .expect("interceptor sink")
            .iter()
            .filter(|frame| matches!(frame.frame, HarnessOutputMessage::InterceptRequest(_)))
            .count()
            == 1,
        "only the earlier draft matches this interceptor"
    );
    let delivered_names = observer
        .lock()
        .expect("observer sink")
        .iter()
        .filter_map(|frame| peel_inner_event(&frame.frame).map(Event::name))
        .filter(|name| {
            *name == tau_proto::EventName::UI_PROMPT_DRAFT
                || *name == tau_proto::EventName::MESSAGE_DELIVERED
        })
        .collect::<Vec<_>>();
    assert_eq!(
        delivered_names,
        vec![
            tau_proto::EventName::UI_PROMPT_DRAFT,
            tau_proto::EventName::MESSAGE_DELIVERED
        ]
    );
}

fn prompt_created_count(h: &Harness) -> u64 {
    let mut cursor = path_crate_event_log::EventLogSeq::new(0);
    let mut count = 0;
    while let Some(entry) = h.runtime_io.event_log.get_next_from(cursor) {
        cursor = entry.seq.next();
        if matches!(entry.event, Event::AgentPromptCreated(_)) {
            count += 1;
        }
    }
    count
}

fn add_second_test_model(h: &mut Harness) {
    let first: tau_proto::ModelId = "echo/model".into();
    let second: tau_proto::ModelId = "other/model".into();
    let mut info = h.provider_runtime.model_info[&first].clone();
    info.id = second.clone();
    let route = h.provider_runtime.model_routes[&first].clone();
    h.provider_runtime.model_info.insert(second.clone(), info);
    h.provider_runtime.model_routes.insert(second, route);
}

fn queue_intercepted_peer_receive(
    h: &mut Harness,
    connection_id: &tau_proto::ConnectionId,
    recipient_id: tau_proto::AgentId,
    suffix: &str,
) {
    // Direct-receive interception fixture; review-on has main lifecycle
    // coverage.
    h.config
        .accepted_harness_settings
        .inter_session
        .review_direct_messages = false;
    h.peer_messaging
        .external_message_peers
        .insert(connection_id.clone());
    let result = h.complete_external_agent_message_auth(
        connection_id.clone(),
        h.session_runtime.current_session_generation,
        tau_proto::ExternalAgentMessageRequest {
            delivery_delay: None,
            request_id: format!("peer-request-{suffix}"),
            message_id: tau_proto::AgentMessageId::parse(format!("peer-message-{suffix}"))
                .expect("test identifier must satisfy its grammar"),
            capability: "test-capability".to_owned(),
            sender_session_id: "sender-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            sender_id: crate::parse_agent_id("sender_agent"),
            recipient_session_id: h.session_runtime.current_session_id.clone(),
            recipient: tau_proto::ExternalAgentMessageRecipient::Exact(recipient_id),
            kind: tau_proto::AgentMessageKind::Message,
            sender_notice: None,
            message: "peer body".to_owned().into(),
        },
        Ok(()),
        Instant::now(),
    );
    assert!(result.is_none(), "success must wait for receive commit");
}

fn committed_peer_receives(h: &Harness) -> Vec<tau_proto::AgentMessageReceived> {
    event_log_events(h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentMessageReceived(received)
                if received.sender_session_id.as_deref() == Some("sender-session") =>
            {
                Some(received)
            }
            _ => None,
        })
        .collect()
}

/// Remote success remains pending while interception parks the exact receive
/// projection and is released only by the post-persistence commit reaction.
#[test]
fn peer_receive_ack_waits_for_intercepted_projection_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let recipient_id = durable_agent_id_for_conversation(&h, &cid).clone();
    let _interceptor = connect_test_tool(&mut h, "peer-receive-interceptor");
    h.handle_extension_event(
        "peer-receive-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let connection_id = tau_proto::ConnectionId::parse("peer-client")
        .expect("test connection id must satisfy the identifier grammar");

    queue_intercepted_peer_receive(&mut h, &connection_id, recipient_id, "commit");

    assert_eq!(h.peer_messaging.pending_external_receive_acks.len(), 1);
    assert!(committed_peer_receives(&h).is_empty());
    h.handle_extension_event(
        "peer-receive-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass receive");
    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
    assert_eq!(committed_peer_receives(&h).len(), 1);
}

/// An interceptor rejection fails and removes the live continuation rather than
/// acknowledging or committing a receive projection.
#[test]
fn peer_receive_interception_drop_never_acknowledges_or_commits() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let recipient_id = durable_agent_id_for_conversation(&h, &cid).clone();
    let _interceptor = connect_test_tool(&mut h, "peer-drop-interceptor");
    h.handle_extension_event(
        "peer-drop-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let connection_id = tau_proto::ConnectionId::parse("peer-client")
        .expect("test connection id must satisfy the identifier grammar");

    queue_intercepted_peer_receive(&mut h, &connection_id, recipient_id.clone(), "drop");
    let rates = h
        .peer_messaging
        .peer_input_rate
        .get_mut(&recipient_id)
        .expect("admission");
    let admitted = *rates.back().expect("parked receive");
    rates.push_front(admitted);
    h.handle_extension_event(
        "peer-drop-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop receive");

    assert_eq!(h.peer_messaging.peer_input_rate[&recipient_id], [admitted]);
    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
    assert!(committed_peer_receives(&h).is_empty());
}

/// Recipient disappearance while a receive is parked invalidates the
/// continuation at commit-time and cannot produce a durable receive.
#[test]
fn peer_receive_target_disappearance_before_commit_fails() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let recipient_id = durable_agent_id_for_conversation(&h, &cid).clone();
    let _interceptor = connect_test_tool(&mut h, "peer-target-interceptor");
    h.handle_extension_event(
        "peer-target-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let connection_id = tau_proto::ConnectionId::parse("peer-client")
        .expect("test connection id must satisfy the identifier grammar");
    let peer_results = connect_test_client(&mut h, "peer-client", tau_proto::ClientKind::External);
    queue_intercepted_peer_receive(&mut h, &connection_id, recipient_id, "target-gone");

    h.remove_agent(&cid);
    h.handle_extension_event(
        "peer-target-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass receive");

    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
    assert!(committed_peer_receives(&h).is_empty());
    let peer_results = peer_results.lock().expect("peer results");
    assert!(
        peer_results.iter().any(|frame| {
            matches!(
                &frame.frame,
                HarnessOutputMessage::ExternalAgentMessageResult(result)
                    if result.request_id == "peer-request-target-gone"
                        && result.failure
                            == Some(tau_proto::ExternalAgentMessageFailure::RecipientStopped)
            )
        }),
        "peer results: {peer_results:?}"
    );
}

/// Current-session bare routing delays its sent projection until the exact
/// receive projection passes interception and commits.
#[test]
fn local_peer_sent_projection_waits_for_receive_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let cid = ensure_test_user_agent(&mut h);
    let _interceptor = connect_test_tool(&mut h, "local-peer-interceptor");
    h.handle_extension_event(
        "local-peer-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.publish_peer_entrypoint_message_from_agent(
        &cid,
        "local peer body".to_owned().into(),
        "local-peer-call".into(),
        ToolName::new("message"),
        tau_proto::ToolType::Function,
        Default::default(),
        None,
    )
    .expect("queue local peer");

    assert!(h.peer_messaging.pending_external_receive_acks.len() == 1);
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentMessageSent(_)))
    );
    h.handle_extension_event(
        "local-peer-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass receive");
    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
    assert!(
        event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentMessageSent(_)))
    );
}

/// Current-session bare routing enforces the same 64 KiB body limit as socket
/// routing before admission or auto-start creation.
#[test]
fn local_peer_oversized_message_rejects_before_auto_start() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let sender = ensure_test_user_agent(&mut h);
    let peer_role = h.config.available_roles["engineer"].clone();
    h.config
        .available_roles
        .insert("peer".to_owned(), peer_role);
    configure_main_role(&mut h, "peer");
    let agents_before = h.agent_runtime.agent_registry.agents.len();

    let error = h
        .publish_peer_entrypoint_message_from_agent(
            &sender,
            "x".repeat(64 * 1024 + 1).into(),
            "oversized-local-peer".into(),
            ToolName::new("message"),
            tau_proto::ToolType::Function,
            Default::default(),
            None,
        )
        .expect_err("oversized local peer message rejected");

    assert_eq!(error, "peer message exceeds the 64 KiB limit");
    assert_eq!(h.agent_runtime.agent_registry.agents.len(), agents_before);
    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
}

/// Current-session routing uses the same admission, auto-start, and post-commit
/// completion path as remote routing, while preserving local sender provenance.
#[test]
fn local_peer_auto_start_reports_started_only_after_receive_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let sender = ensure_test_user_agent(&mut h);
    let peer_role = h.config.available_roles["engineer"].clone();
    h.config
        .available_roles
        .insert("peer".to_owned(), peer_role);
    configure_main_role(&mut h, "peer");
    let _interceptor = connect_test_tool(&mut h, "local-auto-start-interceptor");
    h.handle_extension_event(
        "local-auto-start-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.publish_peer_entrypoint_message_from_agent(
        &sender,
        "auto-start body".to_owned().into(),
        "local-auto-start-call".into(),
        ToolName::new("message"),
        tau_proto::ToolType::Function,
        Default::default(),
        None,
    )
    .expect("queue local auto-start");

    let pending = h
        .peer_messaging
        .pending_external_receive_acks
        .values()
        .next()
        .expect("pending receive");
    assert!(pending.started);
    let recipient_id = pending.expected_receive.recipient_id.clone();
    let recipient_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(recipient_id.as_str())
        .expect("auto-started route");
    let recipient = &h.agent_runtime.agent_registry.agents[recipient_cid];
    assert_eq!(recipient.identity.role.as_deref(), Some("peer"));
    assert_eq!(recipient.identity.parent_agent_id, None);
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentMessageSent(_)))
    );

    h.handle_extension_event(
        "local-auto-start-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass receive");

    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
    assert!(
        event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentMessageSent(_)))
    );
}

/// A parked local auto-start is visible to a remote send immediately, so both
/// precommit deliveries coalesce on one endpoint rather than creating fan-out.
#[test]
fn parked_local_and_remote_peer_sends_coalesce_on_one_auto_start() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let sender = ensure_test_user_agent(&mut h);
    let peer_role = h.config.available_roles["engineer"].clone();
    h.config
        .available_roles
        .insert("peer".to_owned(), peer_role);
    configure_main_role(&mut h, "peer");
    let _interceptor = connect_test_tool(&mut h, "coalesce-interceptor");
    h.handle_extension_event(
        "coalesce-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.publish_peer_entrypoint_message_from_agent(
        &sender,
        "local first".to_owned().into(),
        "coalesce-local-call".into(),
        ToolName::new("message"),
        tau_proto::ToolType::Function,
        Default::default(),
        None,
    )
    .expect("queue local auto-start");
    let recipient = h
        .peer_messaging
        .pending_external_receive_acks
        .values()
        .next()
        .expect("local pending")
        .expected_receive
        .recipient_id
        .clone();
    let connection_id = tau_proto::ConnectionId::parse("coalesce-peer-client")
        .expect("test connection id must satisfy the identifier grammar");
    h.peer_messaging
        .external_message_peers
        .insert(connection_id.clone());
    let remote = h.complete_external_agent_message_auth(
        connection_id,
        h.session_runtime.current_session_generation,
        tau_proto::ExternalAgentMessageRequest {
            delivery_delay: None,
            request_id: "coalesce-remote".to_owned(),
            message_id: tau_proto::AgentMessageId::parse("coalesce-remote-message")
                .expect("test identifier must satisfy its grammar"),
            capability: "capability".to_owned(),
            sender_session_id: "sender-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            sender_id: crate::parse_agent_id("sender_agent"),
            recipient_session_id: h.session_runtime.current_session_id.clone(),
            recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
            kind: tau_proto::AgentMessageKind::Message,
            sender_notice: None,
            message: "remote second".to_owned().into(),
        },
        Ok(()),
        Instant::now(),
    );

    assert!(remote.is_none());
    assert_eq!(
        h.agent_runtime.agent_registry.agents.len(),
        2,
        "sender plus exactly one peer endpoint"
    );
    assert_eq!(h.peer_messaging.pending_external_receive_acks.len(), 2);
    assert!(
        h.peer_messaging
            .pending_external_receive_acks
            .values()
            .all(|pending| pending.expected_receive.recipient_id == recipient)
    );
    assert_eq!(
        h.peer_messaging
            .pending_external_receive_acks
            .values()
            .filter(|pending| pending.started)
            .count(),
        1
    );
}

/// Failed callback correlation cannot consume auto-start authority or create an
/// endpoint, even when the target explicitly configured an auto-start role.
#[test]
fn peer_auto_start_authentication_failure_precedes_spend() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let request = tau_proto::ExternalAgentMessageRequest {
        delivery_delay: None,
        request_id: "auth-before-spend".to_owned(),
        message_id: tau_proto::AgentMessageId::parse("auth-before-spend-message")
            .expect("test identifier must satisfy its grammar"),
        capability: "invalid".to_owned(),
        sender_session_id: "sender-session"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        sender_id: crate::parse_agent_id("sender_agent"),
        recipient_session_id: h.session_runtime.current_session_id.clone(),
        recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
        kind: tau_proto::AgentMessageKind::Message,
        sender_notice: None,
        message: "must not create".to_owned().into(),
    };

    let result = h
        .complete_external_agent_message_auth(
            crate::test_connection_id("peer-client"),
            h.session_runtime.current_session_generation,
            request,
            Err("external message authentication failed".to_owned()),
            Instant::now(),
        )
        .expect("terminal authentication result");

    assert_eq!(
        result.failure,
        Some(tau_proto::ExternalAgentMessageFailure::Rejected)
    );
    assert!(h.agent_runtime.agent_registry.agents.is_empty());
    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
}

/// A callback completion that outlives its session generation or peer socket is
/// rejected before selection, admission, or auto-start creation.
#[test]
fn stale_or_disconnected_auth_completion_cannot_auto_start() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let target_session = h.session_runtime.current_session_id.clone();
    let request = |suffix: &str| tau_proto::ExternalAgentMessageRequest {
        delivery_delay: None,
        request_id: format!("stale-auth-{suffix}"),
        message_id: tau_proto::AgentMessageId::parse(format!("stale-auth-message-{suffix}"))
            .expect("test message id must satisfy its grammar"),
        capability: "valid".to_owned(),
        sender_session_id: "sender-session"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        sender_id: crate::parse_agent_id("sender_agent"),
        recipient_session_id: target_session.clone(),
        recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
        kind: tau_proto::AgentMessageKind::Message,
        sender_notice: None,
        message: "must not create".to_owned().into(),
    };
    let peer: tau_proto::ConnectionId = crate::test_connection_id("peer-client");
    h.peer_messaging.external_message_peers.insert(peer.clone());
    let stale = h
        .complete_external_agent_message_auth(
            peer.clone(),
            h.session_runtime
                .current_session_generation
                .saturating_next(),
            request("generation"),
            Ok(()),
            Instant::now(),
        )
        .expect("stale generation result");
    h.peer_messaging.external_message_peers.remove(&peer);
    let disconnected = h
        .complete_external_agent_message_auth(
            peer,
            h.session_runtime.current_session_generation,
            request("disconnect"),
            Ok(()),
            Instant::now(),
        )
        .expect("disconnected result");

    assert_eq!(
        stale.failure,
        Some(tau_proto::ExternalAgentMessageFailure::TargetSessionChanged)
    );
    assert_eq!(
        disconnected.failure,
        Some(tau_proto::ExternalAgentMessageFailure::Rejected)
    );
    assert!(h.agent_runtime.agent_registry.agents.is_empty());
    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
}

/// Bare entrypoint authority is revalidated at the persistence boundary, so a
/// parked receive cannot commit after the target policy is revoked.
#[test]
fn peer_receive_bare_authority_revocation_before_commit_fails() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    ensure_test_user_agent(&mut h);
    let _interceptor = connect_test_tool(&mut h, "bare-revoke-interceptor");
    h.handle_extension_event(
        "bare-revoke-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let connection_id = tau_proto::ConnectionId::parse("peer-client")
        .expect("test connection id must satisfy the identifier grammar");
    let peer_results = connect_test_client(&mut h, "peer-client", tau_proto::ClientKind::External);
    h.peer_messaging
        .external_message_peers
        .insert(connection_id.clone());
    let result = h.complete_external_agent_message_auth(
        connection_id,
        h.session_runtime.current_session_generation,
        tau_proto::ExternalAgentMessageRequest {
            delivery_delay: None,
            request_id: "bare-revoke".to_owned(),
            message_id: tau_proto::AgentMessageId::parse("bare-revoke-message")
                .expect("test identifier must satisfy its grammar"),
            capability: "capability".to_owned(),
            sender_session_id: "sender-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            sender_id: crate::parse_agent_id("sender_agent"),
            recipient_session_id: h.session_runtime.current_session_id.clone(),
            recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
            kind: tau_proto::AgentMessageKind::Message,
            sender_notice: None,
            message: "peer body".to_owned().into(),
        },
        Ok(()),
        Instant::now(),
    );
    assert!(result.is_none());

    let main = h.main_agent_id().expect("bound main").clone();
    let cid = h.agent_runtime.agent_registry.agent_routes[&main].clone();
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("main")
        .dispatch
        .terminating = true;
    h.handle_extension_event(
        "bare-revoke-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass receive");

    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
    assert!(committed_peer_receives(&h).is_empty());
    let peer_results = peer_results.lock().expect("peer results");
    assert!(
        peer_results.iter().any(|frame| {
            matches!(
                &frame.frame,
                HarnessOutputMessage::ExternalAgentMessageResult(result)
                    if result.request_id == "bare-revoke"
                        && result.failure
                            == Some(tau_proto::ExternalAgentMessageFailure::Rejected)
            )
        }),
        "peer results: {peer_results:?}"
    );
}

/// Losing main before receive commit fails closed without selecting either
/// matching-role worker or replacing the retained main identity.
#[test]
fn peer_receive_bare_target_loss_never_reselects_before_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    ensure_test_user_agent(&mut h);
    h.create_durable_user_agent(
        "s1".parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        "engineer",
    );
    let _interceptor = connect_test_tool(&mut h, "bare-reselect-interceptor");
    h.handle_extension_event(
        "bare-reselect-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let connection_id = tau_proto::ConnectionId::parse("peer-client")
        .expect("test connection id must satisfy the identifier grammar");
    let peer_results = connect_test_client(&mut h, "peer-client", tau_proto::ClientKind::External);
    h.peer_messaging
        .external_message_peers
        .insert(connection_id.clone());
    let result = h.complete_external_agent_message_auth(
        connection_id,
        h.session_runtime.current_session_generation,
        tau_proto::ExternalAgentMessageRequest {
            delivery_delay: None,
            request_id: "bare-reselect".to_owned(),
            message_id: tau_proto::AgentMessageId::parse("bare-reselect-message")
                .expect("test identifier must satisfy its grammar"),
            capability: "capability".to_owned(),
            sender_session_id: "sender-session"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            sender_id: crate::parse_agent_id("sender_agent"),
            recipient_session_id: h.session_runtime.current_session_id.clone(),
            recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
            kind: tau_proto::AgentMessageKind::Message,
            sender_notice: None,
            message: "peer body".to_owned().into(),
        },
        Ok(()),
        Instant::now(),
    );
    assert!(result.is_none());
    let original = h
        .peer_messaging
        .pending_external_receive_acks
        .values()
        .next()
        .expect("pending receive")
        .expected_receive
        .recipient_id
        .clone();
    let original_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(original.as_str())
        .cloned()
        .expect("original route");
    h.remove_agent(&original_cid);

    h.handle_extension_event(
        "bare-reselect-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release stale receive");
    assert!(h.peer_messaging.pending_external_receive_acks.is_empty());
    assert!(committed_peer_receives(&h).is_empty());
    assert_eq!(h.main_agent_id(), Some(&original));
    assert_eq!(h.agent_runtime.agent_registry.agent_routes.len(), 2);
    let peer_results = peer_results.lock().expect("peer results");
    assert!(
        peer_results.iter().any(|frame| {
            matches!(
                &frame.frame,
                HarnessOutputMessage::ExternalAgentMessageResult(result)
                    if result.request_id == "bare-reselect"
                        && result.failure
                            == Some(tau_proto::ExternalAgentMessageFailure::Rejected)
            )
        }),
        "peer results: {peer_results:?}"
    );
}

/// A final response parked before commit must not fan out watch content after
/// removing the watched sender has made that endpoint non-live.
#[test]
fn intercepted_final_response_cannot_fan_out_after_watched_agent_unload() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let watched_cid = ensure_test_user_agent(&mut h);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watched_id = durable_agent_id_for_conversation(&h, &watched_cid).to_string();
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid).to_string();
    h.set_agent_watch(
        &watcher_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let interceptor = connect_test_tool(&mut h, "watch-final-interceptor");
    h.handle_extension_event(
        "watch-final-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.publish_for_agent(
        &watched_cid,
        Event::ProviderResponseFinished(provider_text_response(
            &"sp-parked-watch-final"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
            crate::parse_agent_id(&watched_id),
            "must not cross unload",
        )),
    );
    let (parked, _) = intercepted_payload(&interceptor);
    assert!(matches!(parked, Event::ProviderResponseFinished(_)));

    h.remove_agent(&watched_cid);
    h.handle_extension_event(
        "watch-final-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release final response");

    assert!(
        event_log_events(&h).iter().all(|event| !matches!(
            event,
            Event::AgentMessageReceived(message)
                if message.kind == tau_proto::AgentMessageKind::WatchResponse
                    && message.recipient_id.as_str() == watcher_id
        )),
        "parked final response must not append watch content after unload"
    );
    assert!(h.watchers_for_agent(&watched_id).is_empty());
    h.shutdown().expect("shutdown");
}

/// Ordinary no-tool completion cannot settle a turn while its response is
/// uncommitted; releasing publication must append and reduce the terminal once.
#[test]
fn intercepted_no_tool_response_completes_once_after_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path().join("state")).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let prompt_id =
        tau_proto::AgentPromptId::parse("intercepted-eager-no-tool").expect("valid prompt id");
    seed_agent_thinking(&mut h, &cid, prompt_id.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    let assistant_text = "ordinary eager terminal response long enough to track";
    assert!(
        crate::harness::normalize_loop_text(assistant_text).is_some(),
        "fixture must arm loop-signature tracking"
    );
    h.record_assistant_loop_signature(&cid, Some(assistant_text));
    let interceptor = connect_test_tool(&mut h, "eager-no-tool-response-owner");
    h.handle_extension_event(
        "eager-no-tool-response-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.handle_provider_response_finished(provider_text_response(
        &prompt_id,
        durable_agent_id_for_conversation(&h, &cid),
        assistant_text,
    ))
    .expect("park canonical response");
    let (candidate, _) = intercepted_payload(&interceptor);
    assert!(matches!(
        candidate,
        Event::ProviderResponseFinished(ref response)
            if response.agent_prompt_id == prompt_id
    ));
    assert!(
        !event_log_events(&h).iter().any(|event| matches!(
            event,
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == prompt_id
        )),
        "parked response must remain uncommitted"
    );
    assert!(
        matches!(
            h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
            AgentTurnState::AgentThinking { .. }
        ),
        "ordinary no-tool reduction must wait for commit"
    );
    assert!(
        event_log_events(&h).iter().all(|event| !matches!(
            event,
            Event::AgentPromptSteered(steered)
                if steered.message_class == tau_proto::PromptMessageClass::Internal
                    && steered.text.contains("Loop guard:")
        )),
        "parked response must not advance the loop guard"
    );

    h.handle_extension_event(
        "eager-no-tool-response-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit parked response");
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == prompt_id
            ))
            .count(),
        1
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::Idle
    ));
    assert!(
        event_log_events(&h).iter().all(|event| !matches!(
            event,
            Event::AgentPromptSteered(steered)
                if steered.message_class == tau_proto::PromptMessageClass::Internal
                    && steered.text.contains("Loop guard:")
        )),
        "release must not run the reducer again and cross the loop threshold"
    );
    h.shutdown().expect("shutdown");
}

/// A checkpoint parked before commit owns its provider-qualified model even if
/// `:model` timing changes the loaded agent before prompt materialization.
#[test]
fn intercepted_inference_checkpoint_pins_materialized_model() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    add_second_test_model(&mut h);
    let cid = ensure_test_user_agent(&mut h);
    let interceptor = connect_test_tool(&mut h, "checkpoint-model-owner");
    h.handle_extension_event(
        "checkpoint-model-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("owned by A".to_owned()))
        .expect("dispatch inference");
    let (parked, _) = intercepted_payload(&interceptor);
    let Event::AgentInferenceDispatchStarted(checkpoint) = parked else {
        panic!("checkpoint intercepted");
    };
    assert_eq!(checkpoint.model, "echo/model".into());
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some("other/model".into());
    h.handle_extension_event(
        "checkpoint-model-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release checkpoint");

    let prompt = read_nth_prompt_created(&h, 0);
    assert_eq!(prompt.agent_prompt_id, checkpoint.agent_prompt_id);
    assert_eq!(prompt.model, checkpoint.model);
    h.shutdown().expect("shutdown");
}

/// If a checkpoint's captured route disappears while interception parks the
/// materialized prompt, commit excludes providers and durably terminalizes it.
#[test]
fn intercepted_inference_checkpoint_fails_before_unroutable_send() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let provider_observer =
        connect_test_client(&mut h, "unowned-provider", tau_proto::ClientKind::Provider);
    h.runtime_io
        .bus
        .set_subscriptions(
            &crate::test_connection_id("unowned-provider"),
            Vec::new(),
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_CREATED,
            )],
        )
        .expect("subscribe provider observer");
    let interceptor = connect_test_tool(&mut h, "checkpoint-route-owner");
    h.handle_extension_event(
        "checkpoint-route-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_CREATED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("route vanishes".to_owned()))
        .expect("dispatch inference");
    let (parked, _) = intercepted_payload(&interceptor);
    let Event::AgentPromptCreated(prompt) = parked else {
        panic!("materialized prompt intercepted");
    };
    h.provider_runtime.model_routes.remove(&prompt.model);
    h.handle_extension_event(
        "checkpoint-route-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release checkpoint");

    assert!(
        !provider_observer
            .lock()
            .expect("provider frames")
            .iter()
            .any(|routed| matches!(
                peel_inner_event(&routed.frame),
                Some(Event::AgentPromptCreated(created))
                    if created.agent_prompt_id == prompt.agent_prompt_id
            )),
        "an unroutable owned prompt must not be broadcast to providers"
    );
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::ProviderResponseFinished(response)
            if response.agent_prompt_id == prompt.agent_prompt_id
                && response.stop_reason == tau_proto::ProviderStopReason::Error
    )));
    h.shutdown().expect("shutdown");
}

/// If compact-fact storage fails, the full request continuation is destroyed
/// before any provider can observe it.
#[test]
fn intercepted_prompt_start_append_failure_prevents_provider_delivery() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = echo_harness(&state_dir).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let provider_observer = connect_test_client(
        &mut h,
        "append-fault-observer",
        tau_proto::ClientKind::Provider,
    );
    h.runtime_io
        .bus
        .set_subscriptions(
            &crate::test_connection_id("append-fault-observer"),
            Vec::new(),
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_CREATED,
            )],
        )
        .expect("subscribe provider observer");
    let interceptor = connect_test_tool(&mut h, "prompt-start-append-owner");
    h.handle_extension_event(
        "prompt-start-append-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("append must fail".to_owned()))
        .expect("dispatch inference");
    let (parked, _) = intercepted_payload(&interceptor);
    let Event::AgentPromptStarted(started) = parked else {
        panic!("compact prompt fact intercepted");
    };
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "prompt-start-append-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release compact fact");

    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_dispatches
            .contains(&started.agent_prompt_id)
    );
    assert!(
        !h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("agent events")
            .iter()
            .any(|record| matches!(
                &record.event,
                Event::AgentPromptStarted(value)
                    if value.agent_prompt_id == started.agent_prompt_id
            ))
    );
    assert!(
        !provider_observer
            .lock()
            .expect("provider frames")
            .iter()
            .any(|routed| matches!(
                peel_inner_event(&routed.frame),
                Some(Event::AgentPromptCreated(created))
                    if created.agent_prompt_id == started.agent_prompt_id
            )),
        "a full request must not escape before its compact fact commits"
    );
    h.shutdown().expect("shutdown");
}

/// A parked full request belongs to the exact loaded runtime that materialized
/// it; replacing that runtime invalidates delivery despite stable semantic ids.
#[test]
fn intercepted_prompt_rejects_changed_runtime_incarnation() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let provider_observer =
        connect_test_client(&mut h, "runtime-observer", tau_proto::ClientKind::Provider);
    h.runtime_io
        .bus
        .set_subscriptions(
            &crate::test_connection_id("runtime-observer"),
            Vec::new(),
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_CREATED,
            )],
        )
        .expect("subscribe provider observer");
    let interceptor = connect_test_tool(&mut h, "runtime-prompt-owner");
    h.handle_extension_event(
        "runtime-prompt-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_CREATED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("runtime changes".to_owned()))
        .expect("dispatch inference");
    let (parked, _) = intercepted_payload(&interceptor);
    let Event::AgentPromptCreated(prompt) = parked else {
        panic!("full prompt intercepted");
    };
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .runtime_incarnation += 1;
    h.handle_extension_event(
        "runtime-prompt-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release full prompt");

    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_dispatches
            .contains(&prompt.agent_prompt_id)
    );
    assert!(
        !provider_observer
            .lock()
            .expect("provider frames")
            .iter()
            .any(|routed| matches!(
                peel_inner_event(&routed.frame),
                Some(Event::AgentPromptCreated(created))
                    if created.agent_prompt_id == prompt.agent_prompt_id
            )),
        "a stale runtime continuation must not reach any provider"
    );
    h.shutdown().expect("shutdown");
}

fn assert_unload_disposes_parked_prompt(selector: tau_proto::EventName, owner: &str) {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let interceptor = connect_test_tool(&mut h, owner);
    h.handle_extension_event(
        owner,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(selector)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("park before unload".to_owned()))
        .expect("dispatch inference");
    let (parked, _) = intercepted_payload(&interceptor);
    let prompt_id = match parked {
        Event::AgentPromptStarted(value) => value.agent_prompt_id,
        Event::AgentPromptCreated(value) => value.agent_prompt_id,
        other => panic!("unexpected parked event {}", other.name()),
    };
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        1
    );

    h.remove_agent(&cid);

    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_dispatches
            .contains(&prompt_id)
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .agents
            .contains_key(prompt_id.as_str())
    );
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        1
    );
    h.handle_extension_event(
        owner,
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release parked prompt before durable unload closure");
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_dispatches
            .contains(&prompt_id)
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .agents
            .contains_key(prompt_id.as_str())
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .models
            .contains_key(&prompt_id)
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .operations
            .contains_key(&prompt_id)
    );
    assert!(!h.provider_runtime.pending_prompts.contains_key(&prompt_id));
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        0
    );
    h.shutdown().expect("shutdown");
}

/// Unload retains bookkeeping until the parked materialization and durable
/// cancellation have committed.
#[test]
fn unload_disposes_parked_prompt_materialization() {
    assert_unload_disposes_parked_prompt(
        tau_proto::EventName::AGENT_PROMPT_STARTED,
        "materialization-unload-owner",
    );
}

/// Unload retains bookkeeping after the compact fact commits until the parked
/// full request and durable cancellation have completed.
#[test]
fn unload_disposes_parked_prompt_delivery() {
    assert_unload_disposes_parked_prompt(
        tau_proto::EventName::AGENT_PROMPT_CREATED,
        "delivery-unload-owner",
    );
}

/// Ordinary queued steers retain their exact payload and FIFO suffix through a
/// recoverable semantic-admission rejection before dispatching one successor.
#[test]
fn ordinary_queued_steers_retry_after_capacity_recovery() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid);
    h.set_agent_watch(
        watcher_id.as_str(),
        agent_id.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let watcher_messages_before = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.recipient_id == watcher_id
                && message.kind == tau_proto::AgentMessageKind::WatchPrompt
        })
        .count();
    let first = PendingPrompt::human_ui_watch_notified("retained first steer".to_owned())
        .with_ctx_id(Some("first-ctx".to_owned()));
    let second = PendingPrompt::human_ui_watch_notified("retained second steer".to_owned())
        .with_ctx_id(Some("second-ctx".to_owned()));

    reject_next_semantic_admission(&h);
    h.publish_prompts_as_steered(&cid, vec![first.clone(), second.clone()], None);

    let retained = h
        .prompt_coordination
        .prompt_runtime
        .pending_publish_completions
        .get(&cid)
        .expect("ordinary steer retained");
    let RetainedAgentPublish {
        publication: Some(publication),
        completion:
            AgentPublishCompletion::OrdinarySteer {
                retry_prompts,
                resume_suffix_on_commit,
                ..
            },
    } = retained
    else {
        panic!("ordinary steer owns rejected publication");
    };
    assert_eq!(retry_prompts, &vec![first, second]);
    assert!(*resume_suffix_on_commit);
    assert!(matches!(
        publication.approved_event.as_ref(),
        Event::AgentPromptSteered(steered)
            if steered.text == "retained first steer"
                && steered.ctx_id.as_deref() == Some("first-ctx")
    ));
    assert_eq!(prompt_created_count(&h), 0);
    assert_eq!(
        session_agent_message_received_events(&h)
            .into_iter()
            .filter(|message| {
                message.recipient_id == watcher_id
                    && message.kind == tau_proto::AgentMessageKind::WatchPrompt
            })
            .count(),
        watcher_messages_before,
        "rejected ordinary steer must not notify watchers"
    );
    assert!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("agent records before recovery")
            .iter()
            .all(|record| !matches!(record.event, Event::AgentPromptSteered(_)))
    );

    h.handle_publication_capacity_ready();

    let steers = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent records after recovery")
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPromptSteered(steered) => {
                Some((steered.text.clone(), steered.ctx_id.clone()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        steers,
        vec![
            (
                "retained first steer".to_owned(),
                Some("first-ctx".to_owned())
            ),
            (
                "retained second steer".to_owned(),
                Some("second-ctx".to_owned())
            ),
        ]
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert_eq!(
        event_log_events(&h)
            .into_iter()
            .filter(|event| matches!(
                event,
                Event::AgentPromptCreated(created) if created.agent_id == agent_id
            ))
            .count(),
        1,
        "the retained suffix dispatches one successor for its owning agent"
    );
    let watcher_messages_after = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.recipient_id == watcher_id
                && message.kind == tau_proto::AgentMessageKind::WatchPrompt
        })
        .collect::<Vec<_>>();
    assert_eq!(
        watcher_messages_after.len(),
        watcher_messages_before + 1,
        "retained watcher-eligible steer notifies exactly once after commit: {watcher_messages_after:?}"
    );
    assert_eq!(
        watcher_messages_after
            .last()
            .expect("one new watcher prompt")
            .message,
        "The user is communicating directly with this agent.".into()
    );
}

/// Interceptors can rewrite a notice while preserving its trusted span. Only
/// the committed instruction, not that span alone, spends the agent's notice.
#[test]
fn rewritten_status_reminder_leaves_next_wake_eligible() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("perform checks".into()))
        .expect("active turn");
    let interceptor = connect_test_tool(&mut h, "notice-rewriter");
    h.handle_extension_event(
        "notice-rewriter",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register rewriter");
    for replace in [true, false] {
        h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .turn
            .work_status
            .reset_working_reminder_rounds();
        for _ in 0..3 {
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("agent")
                .turn
                .work_status
                .record_substantive_tool_admission();
            h.queue_working_reminder_if_needed(&cid);
        }
        h.fold_pending_prompts_as_steered(&cid);
        let (mut event, _) = intercepted_payload(&interceptor);
        interceptor.lock().expect("events").clear();
        let Event::AgentPromptSteered(steer) = &mut event else {
            panic!("expected notice")
        };
        assert_eq!(steer.text, crate::harness::STATUS_REMINDER);
        if replace {
            steer.text = ".".repeat(steer.text.len());
        }
        h.handle_extension_event(
            "notice-rewriter",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(replace.then_some(Box::new(event))),
            })),
        )
        .expect("release steer");
    }
    let status = &mut h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .work_status;
    status.reset_working_reminder_rounds();
    for _ in 0..3 {
        status.record_substantive_tool_admission();
        assert!(!status.take_working_reminder());
    }
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

/// A rejected interceptor-approved ordinary steer retries without interception,
/// while only its exact deferred suffix transfers into retained ownership.
#[test]
fn ordinary_steer_retry_preserves_replacement_and_unrelated_deferred_publish() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let other_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let other_agent_id = durable_agent_id_for_conversation(&h, &other_cid);
    h.publish_for_agent(
        &cid,
        Event::ProviderResponseFinished(provider_text_response(
            &tau_proto::AgentPromptId::parse("completed-before-steer").expect("prompt id"),
            agent_id.clone(),
            "intervening response",
        )),
    );
    let interceptor = connect_test_tool(&mut h, "ordinary-steer-retry-owner");
    h.handle_extension_event(
        "ordinary-steer-retry-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register ordinary steer interceptor");

    let mut first = PendingPrompt::human_ui("original first steer".to_owned())
        .with_ctx_id(Some("original-ctx".to_owned()));
    first.user_response_baseline = Some(0);
    let second = PendingPrompt::user("untouched second steer".to_owned());
    let third = PendingPrompt::internal("untouched third steer".to_owned());
    h.publish_prompts_as_steered(
        &cid,
        vec![first.clone(), second.clone(), third.clone()],
        None,
    );
    h.publish_prompts_as_steered(
        &other_cid,
        vec![PendingPrompt::user("unrelated deferred steer".to_owned())],
        None,
    );

    let (mut replacement, _) = intercepted_payload(&interceptor);
    interceptor.lock().expect("interceptor events").clear();
    let Event::AgentPromptSteered(replaced) = &mut replacement else {
        panic!("first ordinary steer intercepted");
    };
    replaced.text = "approved replacement steer".to_owned();
    replaced.ctx_id = Some("approved-ctx".to_owned());
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "ordinary-steer-retry-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(replacement))),
        })),
    )
    .expect("release replacement into semantic admission rejection");

    let retained = h
        .prompt_coordination
        .prompt_runtime
        .pending_publish_completions
        .get(&cid)
        .expect("replacement retained");
    let RetainedAgentPublish {
        publication: Some(publication),
        completion: AgentPublishCompletion::OrdinarySteer { retry_prompts, .. },
    } = retained
    else {
        panic!("ordinary replacement owns retry");
    };
    assert_eq!(retry_prompts, &vec![first, second, third]);
    assert!(matches!(
        publication.approved_event.as_ref(),
        Event::AgentPromptSteered(steered)
            if steered.text == "approved replacement steer"
                && steered.ctx_id.as_deref() == Some("approved-ctx")
                && steered.delayed
    ));
    assert!(matches!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| &pending.event),
        Some(Event::AgentPromptSteered(steered))
            if steered.agent_id == other_agent_id
                && steered.text == "unrelated deferred steer"
    ));
    assert!(
        h.runtime_io.publication.deferred.iter().all(|pending| {
            !matches!(
                pending.event(),
                Event::AgentPromptSteered(steered) if steered.agent_id == agent_id
            )
        }),
        "only the rejected ordinary suffix transfers out of the deferred FIFO"
    );

    interceptor.lock().expect("interceptor events").clear();
    h.handle_extension_event(
        "ordinary-steer-retry-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit unrelated deferred steer");
    h.handle_publication_capacity_ready();

    for expected in ["untouched second steer", "untouched third steer"] {
        let (event, _) = intercepted_payload(&interceptor);
        interceptor.lock().expect("interceptor events").clear();
        assert!(
            matches!(
                &event,
                Event::AgentPromptSteered(steered) if steered.text == expected
            ),
            "expected {expected:?}, got {event:?}"
        );
        h.handle_extension_event(
            "ordinary-steer-retry-owner",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("commit untouched suffix member");
    }

    let steers = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("ordinary agent records")
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPromptSteered(steered) => Some(steered.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        steers,
        vec![
            "approved replacement steer".to_owned(),
            "untouched second steer".to_owned(),
            "untouched third steer".to_owned(),
        ]
    );
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::AgentPromptSteered(prompt)
            if prompt.text == "approved replacement steer" && prompt.delayed)));
    assert!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(other_agent_id.as_str())
            .expect("unrelated agent records")
            .iter()
            .any(|record| matches!(
                &record.event,
                Event::AgentPromptSteered(steered)
                    if steered.text == "unrelated deferred steer"
            ))
    );
}

/// A middle-member rejection preserves the committed prefix and retries only
/// the rejected steer before giving the untouched suffix its first
/// interception.
#[test]
fn ordinary_steer_middle_rejection_preserves_committed_prefix() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let interceptor = connect_test_tool(&mut h, "ordinary-middle-retry-owner");
    h.handle_extension_event(
        "ordinary-middle-retry-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register middle steer interceptor");
    let prompts = vec![
        PendingPrompt::human_ui("committed prefix steer".to_owned()),
        PendingPrompt::user("rejected middle steer".to_owned()),
        PendingPrompt::internal("untouched suffix steer".to_owned()),
    ];

    h.publish_prompts_as_steered(&cid, prompts.clone(), None);
    let (first, _) = intercepted_payload(&interceptor);
    assert!(matches!(
        first,
        Event::AgentPromptSteered(steered) if steered.text == "committed prefix steer"
    ));
    interceptor.lock().expect("interceptor events").clear();
    h.handle_extension_event(
        "ordinary-middle-retry-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit prefix steer");

    let (middle, _) = intercepted_payload(&interceptor);
    assert!(matches!(
        middle,
        Event::AgentPromptSteered(steered) if steered.text == "rejected middle steer"
    ));
    interceptor.lock().expect("interceptor events").clear();
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "ordinary-middle-retry-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("reject middle steer admission");

    let RetainedAgentPublish {
        publication: Some(publication),
        completion: AgentPublishCompletion::OrdinarySteer { retry_prompts, .. },
    } = h
        .prompt_coordination
        .prompt_runtime
        .pending_publish_completions
        .get(&cid)
        .expect("middle steer retained")
    else {
        panic!("middle ordinary steer owns retry");
    };
    assert_eq!(retry_prompts, &prompts[1..]);
    assert!(matches!(
        publication.approved_event.as_ref(),
        Event::AgentPromptSteered(steered) if steered.text == "rejected middle steer"
    ));
    let before_recovery = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("records before middle retry")
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPromptSteered(steered) => Some(steered.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(before_recovery, vec!["committed prefix steer".to_owned()]);

    h.handle_publication_capacity_ready();
    let (suffix, _) = intercepted_payload(&interceptor);
    assert!(matches!(
        suffix,
        Event::AgentPromptSteered(steered) if steered.text == "untouched suffix steer"
    ));
    h.handle_extension_event(
        "ordinary-middle-retry-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit untouched suffix");

    let after_recovery = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("records after middle retry")
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentPromptSteered(steered) => Some(steered.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        after_recovery,
        vec![
            "committed prefix steer".to_owned(),
            "rejected middle steer".to_owned(),
            "untouched suffix steer".to_owned(),
        ]
    );
}

/// A first-suffix persistence failure retains the approved continuation for
/// retry without losing an older transaction's deferred accounting correction.
#[test]
fn rejected_compaction_completion_steer_retries_after_recovery() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    // A canceled transaction blocks inference on its own model, so the
    // next compaction runs on a different model and provider connection.
    let current: tau_proto::ModelId = "test/model".into();
    let old: tau_proto::ModelId = "test/old".into();
    let mut info = h.provider_runtime.model_info[&current].clone();
    info.id = old.clone();
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    h.provider_runtime.model_info.insert(old.clone(), info);
    h.provider_runtime.available_models.push(old.clone());
    let _provider = connect_test_client(&mut h, "old-provider", tau_proto::ClientKind::Provider);
    let old_provider = crate::test_connection_id("old-provider");
    h.provider_runtime
        .model_routes
        .insert(old.clone(), old_provider.clone());
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let select = |h: &mut Harness, model| {
        h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(agent_id.clone()),
                model,
            },
        )
        .expect("select model")
    };
    select(&mut h, old);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        h.session_runtime.current_session_id.clone(),
        Some(agent_id.as_str()),
    );
    let old_prompt = read_nth_prompt_created(&h, 0).agent_prompt_id;
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(agent_id.clone()),
            agent_prompt_id: Some(old_prompt.clone()),
        },
    );
    select(&mut h, current);
    let (agent_id, transaction_id, _, batch_parent) =
        super::lifecycle::seed_restored_compaction_checkpoint(
            &mut h,
            &cid,
            &"test/model".into(),
            "ct-steer-retry",
        );
    h.prompt_coordination
        .compaction_runtime
        .enqueued_inference_checkpoints
        .clear();
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid);
    h.set_agent_watch(
        watcher_id.as_str(),
        agent_id.as_str(),
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let watcher_messages_before = session_agent_message_received_events(&h)
        .into_iter()
        .filter(|message| {
            message.recipient_id == watcher_id
                && message.kind == tau_proto::AgentMessageKind::WatchPrompt
        })
        .count();
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .activation_dispatch = path_crate_agent::ActivationDispatchState::Running {
        id: transaction_id.clone(),
        cut: tau_proto::AgentHead::Root,
        resume_through: Some(batch_parent),
        model: "test/model".into(),
        branch_generation: 0,
        compact_prompt_id: "ap-compact-steer-retry"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        active_attempt_id: "ap-compact-steer-retry".parse().expect("prompt ID"),
    };
    let retry_prompt =
        PendingPrompt::human_ui_watch_notified("retry exact completion steer".to_owned());
    let final_retry_prompt = PendingPrompt::user("retry final completion steer".to_owned());
    let completion = AgentPublishCompletion::StandaloneContinuation {
        transaction_id: transaction_id.clone(),
        model: "test/model".into(),
        activation_cut: tau_proto::AgentHead::Root,
        batch_parent,
        source: None,
        retry_prompts: vec![retry_prompt.clone(), final_retry_prompt],
        complete_on_commit: false,
    };
    let interceptor = connect_test_tool(&mut h, "retry-replacement-owner");
    h.handle_extension_event(
        "retry-replacement-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register replacement interceptor");
    h.publish_event_for_agent_with_completion(
        &cid,
        None,
        Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
            internal_content: None,
            delayed: false,
            self_compaction_terminal: None,
            inference_activation: true,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            agent_id: agent_id.clone(),
            text: retry_prompt.text.clone(),
            trusted_internal_spans: Vec::new(),
            message_class: retry_prompt.message_class,
            internal_kind: retry_prompt.internal_kind(),
            ctx_id: retry_prompt.ctx_id.clone(),
        }),
        Some(completion),
        false,
    );
    let (mut replacement, _) = intercepted_payload(&interceptor);
    let Event::AgentPromptSteered(replaced) = &mut replacement else {
        panic!("steer intercepted");
    };
    replaced.text = "approved replacement steer".to_owned();
    replaced.ctx_id = Some("approved-ctx".to_owned());
    h.handle_disconnect(&old_provider);
    assert!(h.runtime_io.publication.deferred.iter().any(|publish| matches!(
        publish.event(),
        Event::ProviderStandaloneExecutionAccountingCorrected(c) if c.agent_prompt_id == old_prompt
    )));
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "retry-replacement-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(replacement))),
        })),
    )
    .expect("release approved replacement into append failure");
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid),
        "clean storage failure retains the exact retry envelope"
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .activation_dispatch,
        crate::agent::ActivationDispatchState::Running { .. }
    ));
    assert_eq!(prompt_created_count(&h), 1);
    assert_eq!(
        session_agent_message_received_events(&h)
            .into_iter()
            .filter(|message| {
                message.recipient_id == watcher_id
                    && message.kind == tau_proto::AgentMessageKind::WatchPrompt
            })
            .count(),
        watcher_messages_before,
        "rejected steer must not fan out a phantom watcher input"
    );

    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id,
            head: batch_parent,
        }),
    );
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.handle_extension_event(
        "retry-replacement-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release retained retry");
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert_eq!(
        prompt_created_count(&h),
        2,
        "only the watched agent dispatches"
    );
    let events = event_log_events(&h);
    assert_eq!(events.iter().filter(|event| matches!(
        event, Event::ProviderStandaloneExecutionAccountingCorrected(c) if c.agent_prompt_id == old_prompt
    )).count(), 1);
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                Event::AgentPromptSteered(steer) => Some(steer.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["approved replacement steer", "retry final completion steer"]
    );
    assert_eq!(
        session_agent_message_received_events(&h)
            .iter()
            .filter(|msg| msg.recipient_id == watcher_id
                && msg.kind == tau_proto::AgentMessageKind::WatchPrompt
                && msg.delivery_delay == Some(Duration::MAX))
            .count(),
        watcher_messages_before + 1
    );
}

fn session_agent_message_received_events(h: &Harness) -> Vec<tau_proto::AgentMessageReceived> {
    event_log_events(h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentMessageReceived(message) => Some(message),
            _ => None,
        })
        .collect()
}

/// A completion-owned intercepted steer and an independent activation queued
/// behind it retain disjoint envelope ownership; the steer cannot consume the
/// later activation's watermark.
#[test]
fn completion_steer_cannot_steal_queued_activation_ownership() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let (agent_id, transaction_id, _, batch_parent) =
        super::lifecycle::seed_restored_compaction_checkpoint(
            &mut h,
            &cid,
            &"test/model".into(),
            "ct-envelope-ownership",
        );
    h.prompt_coordination
        .compaction_runtime
        .enqueued_inference_checkpoints
        .clear();
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .activation_dispatch = path_crate_agent::ActivationDispatchState::Running {
        id: transaction_id.clone(),
        cut: tau_proto::AgentHead::Root,
        resume_through: Some(batch_parent),
        model: "test/model".into(),
        branch_generation: 0,
        compact_prompt_id: "ap-envelope-compact"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        active_attempt_id: "ap-envelope-compact".parse().expect("prompt ID"),
    };
    let _interceptor = connect_test_tool(&mut h, "completion-envelope-owner");
    h.handle_extension_event(
        "completion-envelope-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let completion_prompt = PendingPrompt::user("completion-owned steer".to_owned());
    h.publish_event_for_agent_with_completion(
        &cid,
        None,
        Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
            internal_content: None,
            delayed: false,
            self_compaction_terminal: None,
            inference_activation: true,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            agent_id: agent_id.clone(),
            text: completion_prompt.text.clone(),
            trusted_internal_spans: Vec::new(),
            message_class: completion_prompt.message_class,
            internal_kind: None,
            ctx_id: None,
        }),
        Some(AgentPublishCompletion::StandaloneContinuation {
            transaction_id,
            model: "test/model".into(),
            activation_cut: tau_proto::AgentHead::Root,
            batch_parent,
            source: None,
            retry_prompts: vec![completion_prompt],
            complete_on_commit: true,
        }),
        false,
    );
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id,
            text: "independent queued activation".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    assert!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                pending.sync_head_for.as_ref().is_some_and(|sync| {
                    sync.suppress_activation_dispatch && sync.completion().is_some()
                })
            })
    );

    h.handle_extension_event(
        "completion-envelope-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release completion steer");
    let independent_node = default_agent_tree(&h)
        .nodes()
        .iter()
        .find_map(|node| {
            matches!(
                &node.entry,
                AgentEntry::UserInput { items, .. }
                    if items.iter().any(|item| matches!(
                        item,
                        ContextItem::Message(MessageItem { content, .. })
                            if content.iter().any(|part| matches!(
                                part,
                                ContentPart::Text { text }
                                    if text == "independent queued activation"
                            ))
                    ))
            )
            .then_some(node.id)
        })
        .expect("independent activation node");
    assert_eq!(h.runtime_io.publication.idle_dispatches.len(), 1);
    assert_eq!(
        h.runtime_io.publication.idle_dispatches[0].activation_through(),
        Some(tau_proto::AgentHead::Node(independent_node))
    );
}

/// Agent-local transaction-id collisions cannot purge another agent's deferred
/// completion batch.
#[test]
fn completion_batch_purge_is_scoped_by_agent_and_transaction() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid_a = ensure_test_user_agent(&mut h);
    let cid_b = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let agent_a = durable_agent_id_for_conversation(&h, &cid_a);
    let agent_b = durable_agent_id_for_conversation(&h, &cid_b);
    let _interceptor = connect_test_tool(&mut h, "batch-collision-owner");
    h.handle_extension_event(
        "batch-collision-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register queue blocker");
    h.publish_event(None, draft_event("hold completion batches"));
    let transaction_id = tau_proto::CompactionTransactionId::parse("ct-0").expect("transaction");
    let completion = |transaction_id, text: &str| AgentPublishCompletion::StandaloneContinuation {
        transaction_id,
        model: "test/model".into(),
        activation_cut: tau_proto::AgentHead::Root,
        batch_parent: tau_proto::AgentHead::Root,
        source: None,
        retry_prompts: vec![PendingPrompt::user(text.to_owned())],
        complete_on_commit: true,
    };
    for (cid, agent_id, text, transaction) in [
        (
            &cid_a,
            agent_a.clone(),
            "agent A completion",
            transaction_id.clone(),
        ),
        (
            &cid_b,
            agent_b,
            "agent B completion",
            transaction_id.clone(),
        ),
        (
            &cid_a,
            agent_a,
            "other transaction",
            tau_proto::CompactionTransactionId::parse("ct-1").expect("transaction"),
        ),
    ] {
        h.publish_event_for_agent_with_completion(
            cid,
            None,
            Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                internal_content: None,
                delayed: false,
                self_compaction_terminal: None,
                inference_activation: true,
                submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
                agent_id,
                text: text.to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                ctx_id: None,
            }),
            Some(completion(transaction, text)),
            false,
        );
    }
    h.discard_deferred_standalone_continuation_batch(&cid_a, &transaction_id);
    assert_eq!(
        h.runtime_io
            .publication
            .deferred
            .iter()
            .filter_map(|publish| match publish.event() {
                Event::AgentPromptSteered(steered) => Some(steered.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["agent B completion", "other transaction"]
    );
}

/// Canceling an unloading agent's intercepted ordinary inference checkpoint
/// preserves and resumes another agent's durable publication from the global
/// deferred FIFO.
#[test]
fn unloading_intercepted_checkpoint_preserves_other_agent_deferred_publish() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid_a = ensure_test_user_agent(&mut h);
    let cid_b = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let agent_a = durable_agent_id_for_conversation(&h, &cid_a);
    let agent_b = durable_agent_id_for_conversation(&h, &cid_b);
    let _interceptor = connect_test_tool(&mut h, "unload-completion-owner");
    h.handle_extension_event(
        "unload-completion-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register completion interceptor");
    let agent_prompt_id = tau_proto::AgentPromptId::parse("ap-unload-a")
        .expect("known-safe AgentPromptId must be valid");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid_a)
        .expect("agent A")
        .dispatch
        .activation_dispatch = path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
        retry: None,
        owner: path_crate_agent::InferenceCheckpointOwner::Inference,
        agent_prompt_id: agent_prompt_id.clone(),
        through: tau_proto::AgentHead::Root,
        dispatch: crate::agent::InferenceDispatchOwnership {
            model: "test/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
        },
    };
    let old_checkpoint =
        Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
            agent_id: agent_a,
            transaction_id: None,
            agent_prompt_id,
            through: tau_proto::AgentHead::Root,
            model: "test/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
            output_length_continuation: None,
        });
    h.publish_for_agent(&cid_a, old_checkpoint.clone());
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.publish_for_agent(
        &cid_b,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: agent_b.clone(),
            head: tau_proto::AgentHead::Root,
        }),
    );
    assert_eq!(h.runtime_io.publication.deferred.len(), 1);

    h.remove_agent(&cid_a);

    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert!(h.runtime_io.publication.deferred.is_empty());
    assert!(h.agent_runtime.agent_registry.agents.contains_key(&cid_b));
    assert!(!event_log_events(&h).contains(&old_checkpoint));
    assert_eq!(
        h.session_runtime
            .agent_store
            .agent(agent_b.as_str())
            .expect("other agent tree")
            .head(),
        None,
        "other agent's deferred head move must commit instead of being dropped"
    );
    assert!(event_log_events(&h).into_iter().any(|event| {
        matches!(
            event,
            Event::AgentHeadMoved(moved)
                if moved.agent_id == agent_b && moved.head == tau_proto::AgentHead::Root
        )
    }));
    h.handle_extension_event(
        "unload-completion-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("replace suspended interceptor registration");
    let surviving_event = draft_event("surviving post-unload event");
    h.publish_event(None, surviving_event.clone());
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    h.handle_extension_event(
        "unload-completion-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("stale pre-unload reply is ignored");
    assert!(event_log_events(&h).contains(&surviving_event));
    assert!(!event_log_events(&h).contains(&old_checkpoint));
}

/// Disconnect clears destructive-cancellation suspension with the old
/// registration, so a reconnected interceptor can register and immediately
/// intercept without first supplying the old connection's stale reply.
#[test]
fn suspended_interceptor_disconnect_reconnects_unsuspended() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let connection_id = "suspended-reconnect";
    let _interceptor = connect_test_tool(&mut h, connection_id);
    h.handle_extension_event(
        connection_id,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register checkpoint interceptor");
    let agent_prompt_id = tau_proto::AgentPromptId::parse("ap-suspended-reconnect")
        .expect("known-safe AgentPromptId must be valid");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .activation_dispatch = path_crate_agent::ActivationDispatchState::AwaitingCheckpoint {
        retry: None,
        owner: path_crate_agent::InferenceCheckpointOwner::Inference,
        agent_prompt_id: agent_prompt_id.clone(),
        through: tau_proto::AgentHead::Root,
        dispatch: crate::agent::InferenceDispatchOwnership {
            model: "test/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
        },
    };
    h.publish_for_agent(
        &cid,
        Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
            agent_id,
            transaction_id: None,
            agent_prompt_id,
            through: tau_proto::AgentHead::Root,
            model: "test/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
            output_length_continuation: None,
        }),
    );
    assert!(h.runtime_io.publication.pending_intercept.is_some());

    h.remove_agent(&cid);
    let typed_connection_id = crate::test_connection_id(connection_id);
    assert!(
        h.runtime_io
            .publication
            .suspended_interceptor_connections
            .contains(&typed_connection_id)
    );
    h.handle_disconnect(&crate::test_connection_id(connection_id));
    assert!(
        !h.runtime_io
            .publication
            .suspended_interceptor_connections
            .contains(&typed_connection_id)
    );

    let reconnected = connect_test_tool(&mut h, connection_id);
    h.handle_extension_event(
        connection_id,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register reconnected interceptor");
    let after_reconnect = draft_event("intercept after reconnect");
    h.publish_event(None, after_reconnect.clone());

    let (intercepted, _) = intercepted_payload(&reconnected);
    assert_eq!(intercepted, after_reconnect);
    assert_eq!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| pending.conn_id.as_str()),
        Some(connection_id)
    );
    h.handle_extension_event(
        connection_id,
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release reconnected interception");
    assert!(event_log_events(&h).contains(&after_reconnect));
}

/// A replay-drift claim parked by interception must remain uniquely pending;
/// after commit its suppression is consumed and the correlated failure blocks
/// recovery without ever creating a compact provider prompt.
#[test]
fn intercepted_reactive_drift_terminalization_never_dispatches() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("overflow".to_owned()))
        .expect("dispatch inference");
    let inference = read_nth_prompt_created(&h, 0);
    let checkpoint = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentInferenceDispatchStarted(checkpoint)
                if checkpoint.agent_prompt_id == inference.agent_prompt_id =>
            {
                Some(checkpoint)
            }
            _ => None,
        })
        .expect("checkpoint");
    let mut planned = context_overflow_response(&inference);
    planned.recovery_disposition = tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned;
    h.publish_for_agent(&cid, Event::ProviderResponseFinished(planned));
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .activation_dispatch = path_crate_agent::ActivationDispatchState::ContextRecoveryPending {
        checkpoint: checkpoint.clone(),
    };

    let interceptor = connect_test_tool(&mut h, "reactive-start-interceptor");
    h.handle_extension_event(
        "reactive-start-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_STANDALONE_COMPACTION_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    h.reconcile_pending_context_recoveries(false);
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .activation_dispatch,
        crate::agent::ActivationDispatchState::ContextRecoveryClaimPending { .. }
    ));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentPromptCreated(prompt)
                    if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
            ))
            .count(),
        0
    );
    let _ = intercepted_payload(&interceptor);
    h.handle_extension_event(
        "reactive-start-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release start");
    assert!(
        h.prompt_coordination
            .compaction_runtime
            .suppressed_starts_is_empty()
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentPromptCreated(prompt)
                    if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
            ))
            .count(),
        0
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .activation_dispatch,
        crate::agent::ActivationDispatchState::None
    ));
    h.shutdown().expect("shutdown");
}

/// Real interception replies cannot flip the harness-owned activation bit in
/// either direction on any canonical transcript fact.
#[test]
fn interception_rejects_activation_bit_forgery_for_all_canonical_facts() {
    for inference_activation in [false, true] {
        for event_name in [
            tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            tau_proto::EventName::AGENT_USER_MESSAGE_INJECTED,
            tau_proto::EventName::AGENT_PROMPT_STEERED,
        ] {
            let tmp = TempDir::new().expect("tempdir");
            let mut h = echo_harness(tmp.path()).expect("harness");
            let cid = ensure_test_user_agent(&mut h);
            let agent_id = durable_agent_id_for_conversation(&h, &cid);
            let original = match &event_name {
                event if *event == tau_proto::EventName::AGENT_PROMPT_SUBMITTED => {
                    Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                        internal_content: None,
                        delayed: false,
                        inference_activation,
                        agent_id,
                        text: "submitted".to_owned(),
                        trusted_internal_spans: Vec::new(),
                        message_class: tau_proto::PromptMessageClass::User,
                        internal_kind: None,
                        originator: tau_proto::PromptOriginator::User,
                        submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                        display_name: None,
                        ctx_id: None,
                    })
                }
                event if *event == tau_proto::EventName::AGENT_USER_MESSAGE_INJECTED => {
                    Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                        discovery_context: None,
                        inference_activation,
                        agent_id,
                        text: "injected".to_owned(),
                        message_class: tau_proto::PromptMessageClass::Internal,
                    })
                }
                event if *event == tau_proto::EventName::AGENT_PROMPT_STEERED => {
                    Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                        internal_content: None,
                        delayed: false,
                        self_compaction_terminal: None,
                        inference_activation,
                        submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
                        agent_id,
                        text: "steered".to_owned(),
                        trusted_internal_spans: Vec::new(),
                        message_class: tau_proto::PromptMessageClass::User,
                        internal_kind: None,
                        ctx_id: None,
                    })
                }
                _ => unreachable!("selected canonical fact"),
            };
            let _interceptor = connect_test_tool(&mut h, "activation-rewriter");
            h.handle_extension_event(
                "activation-rewriter",
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(event_name)],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("intercept registration");

            h.publish_for_agent(&cid, original.clone());
            let mut replacement = original.clone();
            match &mut replacement {
                Event::AgentPromptSubmitted(prompt) => {
                    prompt.inference_activation = !inference_activation;
                }
                Event::AgentUserMessageInjected(prompt) => {
                    prompt.inference_activation = !inference_activation;
                }
                Event::AgentPromptSteered(prompt) => {
                    prompt.inference_activation = !inference_activation;
                }
                _ => unreachable!(),
            }
            h.handle_extension_event(
                "activation-rewriter",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(Some(Box::new(replacement.clone()))),
                })),
            )
            .expect("intercept reply");

            let events = event_log_events(&h);
            assert!(events.contains(&original));
            assert!(!events.contains(&replacement));
        }
    }
}

/// Interceptors may rewrite ordinary steered text but cannot change the
/// harness-stamped provenance that selects provider presentation.
#[test]
fn interception_rejects_steered_submission_source_forgery() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let interceptor = connect_test_tool(&mut h, "steered-source-rewriter");
    h.handle_extension_event(
        "steered-source-rewriter",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let original = Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
        internal_content: None,
        delayed: false,
        self_compaction_terminal: None,
        inference_activation: true,
        submission_source: tau_proto::PromptSubmissionSource::HumanUi,
        agent_id,
        text: "steered".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::User,
        internal_kind: None,
        ctx_id: None,
    });

    h.publish_for_agent(&cid, original.clone());
    let mut replacement = original.clone();
    let Event::AgentPromptSteered(prompt) = &mut replacement else {
        unreachable!()
    };
    prompt.submission_source = tau_proto::PromptSubmissionSource::HarnessInternal;
    h.handle_extension_event(
        "steered-source-rewriter",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(replacement.clone()))),
        })),
    )
    .expect("intercept reply");

    let events = event_log_events(&h);
    assert!(events.contains(&original));
    assert!(!events.contains(&replacement));
    h.publish_for_agent(&cid, original.clone());
    let mut replacement = original.clone();
    let Event::AgentPromptSteered(prompt) = &mut replacement else {
        unreachable!()
    };
    prompt.delayed = true;
    h.handle_extension_event(
        "steered-source-rewriter",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(replacement.clone()))),
        })),
    )
    .expect("reject forged delay metadata");
    assert!(!event_log_events(&h).contains(&replacement));
    drop(interceptor);
    h.shutdown().expect("shutdown");
}

/// Interceptors cannot add, remove, or rewrite harness-owned submitted-prompt
/// provenance, while ordinary untagged submitted text remains replaceable.
#[test]
fn interception_preserves_internal_prompt_kind_and_text() {
    let agent_id = tau_proto::AgentId::parse("main").expect("agent id");
    assert_interception_preserves_internal_prompt_kind_and_text(
        tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id,
            text: "configured submitted alert".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::Internal,
            internal_kind: Some(tau_proto::InternalPromptKind::ContextSizeAlert),
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            display_name: None,
            ctx_id: None,
        }),
    );
}

/// Interception cannot mutate the internal kind or text of a harness-authored
/// steered context-size alert.
#[test]
fn interception_preserves_internal_steered_prompt_kind_and_text() {
    assert_interception_preserves_internal_prompt_kind_and_text(
        tau_proto::EventName::AGENT_PROMPT_STEERED,
        Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
            internal_content: None,
            delayed: false,
            self_compaction_terminal: None,
            inference_activation: true,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
            text: "configured steered alert".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::Internal,
            internal_kind: Some(tau_proto::InternalPromptKind::ContextSizeAlert),
            ctx_id: None,
        }),
    );
}

/// Interception cannot mutate the internal kind or text of a harness-authored
/// background tool completion prompt.
#[test]
fn interception_preserves_background_completion_prompt_kind_and_text() {
    assert_interception_preserves_internal_prompt_kind_and_text(
        tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
            text: "Tool call `completed` completed. Its result is queued. Call `wait` to consume \
                   it when useful; otherwise, you can leave it queued."
                .to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::Internal,
            internal_kind: Some(tau_proto::InternalPromptKind::BackgroundToolCompletion),
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            display_name: None,
            ctx_id: None,
        }),
    );
}

fn assert_interception_preserves_internal_prompt_kind_and_text(
    event_name: tau_proto::EventName,
    tagged: Event,
) {
    let mut removed_tag = tagged.clone();
    let mut rewritten_text = tagged.clone();
    let mut rewritten_spans = tagged.clone();
    match &mut removed_tag {
        Event::AgentPromptSubmitted(prompt) => prompt.internal_kind = None,
        Event::AgentPromptSteered(prompt) => prompt.internal_kind = None,
        _ => unreachable!(),
    }
    match &mut rewritten_text {
        Event::AgentPromptSubmitted(prompt) => prompt.text = "rewritten alert".to_owned(),
        Event::AgentPromptSteered(prompt) => prompt.text = "rewritten alert".to_owned(),
        _ => unreachable!(),
    }
    match &mut rewritten_spans {
        Event::AgentPromptSubmitted(prompt) => {
            prompt.trusted_internal_spans = vec![tau_proto::TrustedInternalSpan {
                authority: tau_proto::ContextAuthority::System,
                envelope: None,
                start: 0,
                end: 1,
            }];
        }
        Event::AgentPromptSteered(prompt) => {
            prompt.trusted_internal_spans = vec![tau_proto::TrustedInternalSpan {
                authority: tau_proto::ContextAuthority::System,
                envelope: None,
                start: 0,
                end: 1,
            }];
        }
        _ => unreachable!(),
    }
    let untagged = removed_tag.clone();
    let mut rewritten_untagged = untagged.clone();
    match &mut rewritten_untagged {
        Event::AgentPromptSubmitted(prompt) => {
            prompt.text = "rewritten untagged prompt".to_owned();
        }
        Event::AgentPromptSteered(prompt) => {
            prompt.text = "rewritten untagged prompt".to_owned();
        }
        _ => unreachable!(),
    }
    let mut forged_tag = untagged.clone();
    match &mut forged_tag {
        Event::AgentPromptSubmitted(prompt) => {
            prompt.internal_kind = Some(tau_proto::InternalPromptKind::ContextSizeAlert);
        }
        Event::AgentPromptSteered(prompt) => {
            prompt.internal_kind = Some(tau_proto::InternalPromptKind::ContextSizeAlert);
        }
        _ => unreachable!(),
    }

    for (original, replacement) in [
        (tagged.clone(), removed_tag),
        (tagged.clone(), rewritten_text),
        (tagged.clone(), rewritten_spans),
        (untagged.clone(), forged_tag),
    ] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = echo_harness(tmp.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        let mut original = original;
        let mut replacement = replacement;
        for event in [&mut original, &mut replacement] {
            set_internal_prompt_fixture_agent(event, &agent_id);
        }
        let _interceptor = connect_test_tool(&mut h, "context-alert-rewriter");
        h.handle_extension_event(
            "context-alert-rewriter",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(event_name.clone())],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept registration");

        h.publish_for_agent(&cid, original.clone());
        h.handle_extension_event(
            "context-alert-rewriter",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(replacement.clone()))),
            })),
        )
        .expect("intercept reply");

        let events = event_log_events(&h);
        assert!(events.contains(&original));
        assert!(!events.contains(&replacement));
    }

    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let mut untagged = untagged;
    let mut rewritten_untagged = rewritten_untagged;
    for event in [&mut untagged, &mut rewritten_untagged] {
        set_internal_prompt_fixture_agent(event, &agent_id);
    }
    let _interceptor = connect_test_tool(&mut h, "ordinary-prompt-rewriter");
    h.handle_extension_event(
        "ordinary-prompt-rewriter",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(event_name)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");

    h.publish_for_agent(&cid, untagged.clone());
    h.handle_extension_event(
        "ordinary-prompt-rewriter",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(rewritten_untagged.clone()))),
        })),
    )
    .expect("intercept reply");

    let events = event_log_events(&h);
    assert!(!events.contains(&untagged));
    assert!(events.contains(&rewritten_untagged));
}

/// Accepted prompt rewrites invalidate display semantics without changing the
/// rewrite contract; metadata-only edits cannot substitute a different UI body.
#[test]
fn interception_keeps_internal_content_coherent_for_submitted_and_steered_prompts() {
    for steered in [false, true] {
        for rewrite_text in [false, true] {
            let tmp = TempDir::new().expect("tempdir");
            let mut h = echo_harness(tmp.path()).expect("harness");
            let cid = ensure_test_user_agent(&mut h);
            let agent_id = durable_agent_id_for_conversation(&h, &cid);
            let original_content = tau_proto::InternalPromptContent::Data("original".into())
                .with_audio(tau_proto::AudioReference {
                    blob: tau_proto::BlobDescriptor::from_bytes(
                        b"OggS...",
                        tau_proto::BlobIdentity::anonymous(),
                    )
                    .expect("descriptor"),
                })
                .expect("bounded");
            let replacement_content = tau_proto::InternalPromptContent::Data("replaced".into());
            let pending = PendingPrompt::extension_content(
                original_content.clone(),
                crate::test_extension_name("utils-ext"),
                None,
            );
            let original = if steered {
                Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
                    internal_content: pending.internal_content,
                    delayed: false,
                    inference_activation: false,
                    agent_id,
                    text: pending.text,
                    trusted_internal_spans: pending.trusted_internal_spans,
                    message_class: pending.message_class,
                    submission_source: pending.submission_source,
                    self_compaction_terminal: None,
                    internal_kind: None,
                    ctx_id: None,
                })
            } else {
                Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                    internal_content: pending.internal_content,
                    delayed: false,
                    inference_activation: false,
                    agent_id,
                    text: pending.text,
                    trusted_internal_spans: pending.trusted_internal_spans,
                    message_class: pending.message_class,
                    submission_source: pending.submission_source,
                    originator: tau_proto::PromptOriginator::User,
                    internal_kind: None,
                    display_name: None,
                    ctx_id: None,
                })
            };
            let mut replacement = original.clone();
            let (text, content) = match &mut replacement {
                Event::AgentPromptSubmitted(prompt) => {
                    (&mut prompt.text, &mut prompt.internal_content)
                }
                Event::AgentPromptSteered(prompt) => {
                    (&mut prompt.text, &mut prompt.internal_content)
                }
                _ => unreachable!(),
            };
            *content = Some(replacement_content.clone());
            if rewrite_text {
                *text = replacement_content.render();
            }
            let mut expected = replacement.clone();
            let retained = if rewrite_text {
                None
            } else {
                Some(original_content)
            };
            match &mut expected {
                Event::AgentPromptSubmitted(prompt) => prompt.internal_content = retained,
                Event::AgentPromptSteered(prompt) => prompt.internal_content = retained,
                _ => unreachable!(),
            }
            let _interceptor = connect_test_tool(&mut h, "body-rewriter");
            h.handle_extension_event(
                "body-rewriter",
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(if steered {
                        tau_proto::EventName::AGENT_PROMPT_STEERED
                    } else {
                        tau_proto::EventName::AGENT_PROMPT_SUBMITTED
                    })],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("register interceptor");
            h.publish_for_agent(&cid, original);
            h.handle_extension_event(
                "body-rewriter",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(Some(Box::new(replacement))),
                })),
            )
            .expect("replace prompt");
            assert!(event_log_events(&h).contains(&expected));
            h.shutdown().expect("shutdown");
        }
    }
}

/// Binds either internal-prompt fixture shape to the harness-created agent.
fn set_internal_prompt_fixture_agent(event: &mut Event, agent_id: &tau_proto::AgentId) {
    match event {
        Event::AgentPromptSubmitted(prompt) => prompt.agent_id = agent_id.clone(),
        Event::AgentPromptSteered(prompt) => prompt.agent_id = agent_id.clone(),
        _ => unreachable!("internal prompt fixture"),
    }
}

/// Sink that rejects intercepted frames to exercise failed-delivery recovery.
struct FailingInterceptSink;

impl ConnectionSink for FailingInterceptSink {
    fn send(&mut self, _event: RoutedFrame) -> Result<(), ConnectionSendError> {
        Err(ConnectionSendError::new("test sink closed"))
    }
}

fn connect_named_test_tool(
    h: &mut Harness,
    connection_id: &str,
    component_name: &str,
) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    h.runtime_io.bus.connect(Connection::new(
        PendingConnectionMetadata {
            id: Some(crate::test_connection_id(connection_id)),
            name: crate::test_extension_name(component_name),
            kind: tau_proto::ClientKind::Tool,
            origin: ConnectionOrigin::InMemory,
        },
        Box::new(TestSink {
            events: Arc::clone(&events),
        }),
    ));
    events
}

fn connect_failing_test_tool(h: &mut Harness, name: &str) {
    h.runtime_io.bus.connect(Connection::new(
        PendingConnectionMetadata {
            id: Some(crate::test_connection_id(name)),
            name: crate::test_extension_name(name),
            kind: tau_proto::ClientKind::Tool,
            origin: ConnectionOrigin::InMemory,
        },
        Box::new(FailingInterceptSink),
    ));
}

#[test]
fn interception_exact_selector_intercepts_before_log() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let interceptor = connect_test_tool(&mut h, "interceptor");
    let start_seq = h.runtime_io.event_log.next_seq();

    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let after_registration_seq = h.runtime_io.event_log.next_seq();

    h.publish_event(None, draft_event("held"));

    let (event, persist) = intercepted_payload(&interceptor);
    assert_eq!(event, draft_event("held"));
    assert!(!persist, "UiPromptDraft defaults to `persist=false`");
    assert_eq!(h.runtime_io.event_log.next_seq(), after_registration_seq);
    assert!(after_registration_seq.get() < start_seq.get() + 2);
}

#[test]
fn interception_drop_prevents_final_delivery() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let after_registration_seq = h.runtime_io.event_log.next_seq();

    // UiPromptDraft is not on the must-pass list, so an explicit Drop
    // really does drop it.
    h.publish_event(None, draft_event("dropped"));
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop reply");

    assert_eq!(h.runtime_io.event_log.next_seq(), after_registration_seq);
}

/// Display-name requests remain unprojected while interception is pending, and
/// a committed replacement updates only the stable agent named by that payload.
#[test]
fn intercepted_display_name_projects_only_committed_replacement_target() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let session_id = h.session_runtime.current_session_id.clone();
    let first_cid = ensure_test_user_agent(&mut h);
    let first_id = durable_agent_id_for_conversation(&h, &first_cid);
    let second_cid = h.create_durable_user_agent(session_id.clone(), "engineer");
    let second_id = durable_agent_id_for_conversation(&h, &second_cid);
    for (agent_id, display_name) in [(&first_id, "Alpha"), (&second_id, "Delta")] {
        h.handle_ui_set_agent_display_name(
            crate::harness::harness_connection_id(),
            tau_proto::UiSetAgentDisplayName {
                session_id: session_id.clone(),
                agent_id: agent_id.clone(),
                display_name: display_name.to_owned(),
            },
        )
        .expect("seed display name");
    }

    let interceptor = connect_test_tool(&mut h, "display-name-interceptor");
    h.handle_extension_event(
        "display-name-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_DISPLAY_NAME_SET,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register display-name interceptor");
    h.handle_ui_set_agent_display_name(
        crate::harness::harness_connection_id(),
        tau_proto::UiSetAgentDisplayName {
            session_id: session_id.clone(),
            agent_id: first_id.clone(),
            display_name: "Beta".to_owned(),
        },
    )
    .expect("request intercepted rename");

    assert_eq!(
        h.agent_runtime.agent_registry.agents[&first_cid]
            .identity
            .display_name
            .as_deref(),
        Some("Alpha"),
        "pending rename must not project eagerly"
    );
    assert_eq!(
        h.session_runtime
            .agent_store
            .agent(first_id.as_str())
            .expect("first tree")
            .display_name(),
        Some("Alpha")
    );
    let (pending, persist) = intercepted_payload(&interceptor);
    assert!(persist);
    assert!(matches!(
        pending,
        Event::AgentDisplayNameSet(ref name)
            if name.agent_id == first_id && name.display_name == "Beta"
    ));

    h.handle_extension_event(
        "display-name-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(Event::AgentDisplayNameSet(
                tau_proto::AgentDisplayNameSet {
                    agent_id: second_id.clone(),
                    display_name: "  Charlie  ".to_owned(),
                },
            )))),
        })),
    )
    .expect("commit retargeted replacement");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&first_cid]
            .identity
            .display_name
            .as_deref(),
        Some("Alpha")
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&second_cid]
            .identity
            .display_name
            .as_deref(),
        Some("Charlie")
    );
    assert_eq!(
        h.session_runtime
            .agent_store
            .agent(second_id.as_str())
            .expect("second tree")
            .display_name(),
        Some("Charlie")
    );
    h.shutdown().expect("shutdown");

    let mut resumed =
        echo_harness_with_start_reason("s1", tmp.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let first_cid = resumed.agent_runtime.agent_registry.agent_routes[&first_id].clone();
    let second_cid = resumed.agent_runtime.agent_registry.agent_routes[&second_id].clone();
    assert_eq!(
        resumed.agent_runtime.agent_registry.agents[&first_cid]
            .identity
            .display_name
            .as_deref(),
        Some("Alpha")
    );
    assert_eq!(
        resumed.agent_runtime.agent_registry.agents[&second_cid]
            .identity
            .display_name
            .as_deref(),
        Some("Charlie")
    );
    resumed.shutdown().expect("shutdown resumed harness");
}

/// Dropped and invalid queued renames never project, while a later committed
/// request wins in publication order without rollback to submitted names.
#[test]
fn intercepted_display_name_drop_and_invalid_replacement_preserve_commit_order() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let session_id = h.session_runtime.current_session_id.clone();
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_ui_set_agent_display_name(
        crate::harness::harness_connection_id(),
        tau_proto::UiSetAgentDisplayName {
            session_id: session_id.clone(),
            agent_id: agent_id.clone(),
            display_name: "Alpha".to_owned(),
        },
    )
    .expect("seed name");
    let _interceptor = connect_test_tool(&mut h, "display-order-interceptor");
    h.handle_extension_event(
        "display-order-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_DISPLAY_NAME_SET,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    for display_name in ["Beta", "Charlie"] {
        h.handle_ui_set_agent_display_name(
            crate::harness::harness_connection_id(),
            tau_proto::UiSetAgentDisplayName {
                session_id: session_id.clone(),
                agent_id: agent_id.clone(),
                display_name: display_name.to_owned(),
            },
        )
        .expect("queue rename");
    }
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .display_name
            .as_deref(),
        Some("Alpha")
    );
    h.handle_extension_event(
        "display-order-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop Beta");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .display_name
            .as_deref(),
        Some("Alpha")
    );
    h.handle_extension_event(
        "display-order-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit Charlie");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .display_name
            .as_deref(),
        Some("Charlie")
    );

    h.handle_ui_set_agent_display_name(
        crate::harness::harness_connection_id(),
        tau_proto::UiSetAgentDisplayName {
            session_id,
            agent_id: agent_id.clone(),
            display_name: "Delta".to_owned(),
        },
    )
    .expect("queue invalid replacement source");
    h.handle_extension_event(
        "display-order-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(Event::AgentDisplayNameSet(
                tau_proto::AgentDisplayNameSet {
                    agent_id: agent_id.clone(),
                    display_name: "   ".to_owned(),
                },
            )))),
        })),
    )
    .expect("reject invalid replacement at semantic admission");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .display_name
            .as_deref(),
        Some("Charlie")
    );
    assert_eq!(
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("agent tree")
            .display_name(),
        Some("Charlie")
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter_map(|event| match event {
                Event::AgentDisplayNameSet(name) if name.agent_id == agent_id => {
                    Some(name.display_name.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec!["Alpha", "Charlie"]
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn interception_pass_through_reaches_log_after_last_interceptor() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let after_registration_seq = h.runtime_io.event_log.next_seq();

    h.publish_event(None, draft_event("released"));
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(after_registration_seq)
        .expect("released event in log");
    assert_eq!(entry.event, draft_event("released"));
}

#[test]
fn interception_reply_can_modify_event() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let after_registration_seq = h.runtime_io.event_log.next_seq();

    h.publish_event(None, draft_event("original"));
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(draft_event("modified")))),
        })),
    )
    .expect("modifying reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(after_registration_seq)
        .expect("modified event in log");
    assert_eq!(entry.event, draft_event("modified"));
}

#[test]
fn interception_cannot_modify_mandatory_harness_notice() {
    // Mandatory harness diagnostics include extension config parse failures.
    // Interceptors may observe them, but must not be able to blank or downgrade
    // the message and recreate the same silent-fallback failure for live UIs.
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::HARNESS_NOTICE)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let after_registration_seq = h.runtime_io.event_log.next_seq();

    h.emit_info_important("extension core-shell rejected its config");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(Event::HarnessNotice(
                tau_proto::HarnessNotice {
                    kind: "test.info".to_owned(),
                    message: String::new(),
                    level: tau_proto::NoticeLevel::Info,
                    purpose: tau_proto::NoticePurpose::Diagnostic,
                },
            )))),
        })),
    )
    .expect("mutating reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(after_registration_seq)
        .expect("important info in log");
    assert!(matches!(
        entry.event,
        Event::HarnessNotice(info)
            if info.level == tau_proto::NoticeLevel::Warning
                && info.message == "extension core-shell rejected its config"
    ));
}

#[test]
fn interception_cannot_modify_critical_harness_notice() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::HARNESS_NOTICE)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let after_registration_seq = h.runtime_io.event_log.next_seq();

    h.emit_notice(
        "test.critical",
        tau_proto::NoticeLevel::Critical,
        tau_proto::NoticePurpose::Alert,
        "critical failure",
    );
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(Event::HarnessNotice(
                tau_proto::HarnessNotice {
                    kind: "test.info".to_owned(),
                    message: "downgraded".to_owned(),
                    level: tau_proto::NoticeLevel::Info,
                    purpose: tau_proto::NoticePurpose::Diagnostic,
                },
            )))),
        })),
    )
    .expect("mutating reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(after_registration_seq)
        .expect("critical notice in log");
    assert!(matches!(
        entry.event,
        Event::HarnessNotice(info)
            if info.level == tau_proto::NoticeLevel::Critical
                && info.kind == "test.critical"
                && info.purpose == tau_proto::NoticePurpose::Alert
                && info.message == "critical failure"
    ));
}

#[test]
fn interception_cannot_drop_critical_harness_notice() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::HARNESS_NOTICE)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let after_registration_seq = h.runtime_io.event_log.next_seq();

    h.emit_notice(
        "test.critical",
        tau_proto::NoticeLevel::Critical,
        tau_proto::NoticePurpose::Alert,
        "critical failure",
    );
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(after_registration_seq)
        .expect("critical notice in log");
    assert!(matches!(
        entry.event,
        Event::HarnessNotice(info)
            if info.level == tau_proto::NoticeLevel::Critical
                && info.kind == "test.critical"
                && info.purpose == tau_proto::NoticePurpose::Alert
                && info.message == "critical failure"
    ));
}

#[test]
fn interception_cannot_escalate_non_mandatory_harness_notice() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::HARNESS_NOTICE)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let after_registration_seq = h.runtime_io.event_log.next_seq();

    h.emit_info("ordinary notice");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(Event::HarnessNotice(
                tau_proto::HarnessNotice {
                    kind: tau_proto::notice_kind::EXTENSION_CONFIG_ERROR.to_owned(),
                    message: "edited message".to_owned(),
                    level: tau_proto::NoticeLevel::Critical,
                    purpose: tau_proto::NoticePurpose::Alert,
                },
            )))),
        })),
    )
    .expect("mutating reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(after_registration_seq)
        .expect("notice in log");
    assert!(matches!(
        entry.event,
        Event::HarnessNotice(info)
            if info.level == tau_proto::NoticeLevel::Info
                && info.kind == tau_proto::notice_kind::HARNESS_NOTICE
                && info.purpose == tau_proto::NoticePurpose::Diagnostic
                && info.message == "edited message"
    ));
}

#[test]
fn interception_priority_orders_lower_values_first() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let low = connect_test_tool(&mut h, "low");
    let high = connect_test_tool(&mut h, "high");
    for (name, priority) in [("low", 10), ("high", 0)] {
        h.handle_extension_event(
            name,
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
                priority: InterceptionPriority::new(priority),
            })),
        )
        .expect("intercept registration");
    }

    h.publish_event(None, draft_event("ordered"));

    assert!(
        high.lock()
            .expect("high events")
            .iter()
            .any(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
    );
    assert!(
        !low.lock()
            .expect("low events")
            .iter()
            .any(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
    );
}

#[test]
fn interception_same_priority_orders_by_component_name_and_redelivery_continues() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let alpha = connect_test_tool(&mut h, "alpha");
    let beta = connect_test_tool(&mut h, "beta");
    for name in ["beta", "alpha"] {
        h.handle_extension_event(
            name,
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept registration");
    }

    h.publish_event(None, draft_event("chain"));
    assert!(
        alpha
            .lock()
            .expect("alpha events")
            .iter()
            .any(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
    );
    assert!(
        !beta
            .lock()
            .expect("beta events")
            .iter()
            .any(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
    );

    h.handle_extension_event(
        "alpha",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("alpha pass");
    assert!(
        beta.lock()
            .expect("beta events")
            .iter()
            .any(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
    );
}

#[test]
fn interception_exact_beats_prefix_even_with_lower_prefix_priority() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let exact = connect_test_tool(&mut h, "exact");
    let prefix = connect_test_tool(&mut h, "prefix");
    h.handle_extension_event(
        "prefix",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Prefix("ui".to_owned())],
            priority: InterceptionPriority::new(-100),
        })),
    )
    .expect("prefix registration");
    h.handle_extension_event(
        "exact",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(100),
        })),
    )
    .expect("exact registration");

    h.publish_event(None, draft_event("exact"));

    assert!(
        exact
            .lock()
            .expect("exact events")
            .iter()
            .any(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
    );
    assert!(
        !prefix
            .lock()
            .expect("prefix events")
            .iter()
            .any(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
    );
}

#[test]
fn interception_pass_advances_past_responding_interceptor() {
    // With the new InterceptReply protocol the cursor lives on the
    // harness side and always advances strictly past the interceptor
    // that just replied. The old "Emit with interception: None
    // restarts" pattern is gone — a Pass(None) reply does *not* loop
    // the event back through the same interceptor.
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");

    h.publish_event(None, draft_event("once"));
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass reply");

    let count = interceptor
        .lock()
        .expect("events")
        .iter()
        .filter(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
        .count();
    assert_eq!(
        count, 1,
        "pass-through must not re-trigger the same interceptor"
    );
}

/// Ensures same-priority cursor advancement uses full registration order rather
/// than connection-id order alone.
#[test]
fn interception_cursor_uses_full_registration_order() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let first = connect_named_test_tool(&mut h, "z-conn", "alpha-component");
    let second = connect_named_test_tool(&mut h, "a-conn", "beta-component");

    for connection_id in ["z-conn", "a-conn"] {
        h.handle_extension_event(
            connection_id,
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept registration");
    }

    h.publish_event(None, draft_event("ordered"));
    h.handle_extension_event(
        "z-conn",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("first pass reply");

    assert_eq!(
        first
            .lock()
            .expect("first events")
            .iter()
            .filter(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
            .count(),
        1
    );
    assert_eq!(
        second
            .lock()
            .expect("second events")
            .iter()
            .filter(|event| matches!(event.frame, HarnessOutputMessage::InterceptRequest(_)))
            .count(),
        1,
        "same-priority cursor must follow component-name ordering, not connection-id ordering"
    );
}

#[test]
fn interception_defers_subsequent_publishes_until_reply() {
    // Regression for the "Ready" loop: while one publish is parked
    // waiting on an InterceptReply, the harness must defer any
    // subsequent publishes rather than commit them out of order.
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    // Publish two: the first parks in interception (matches the
    // selector); the second does NOT match and so would, in the
    // buggy world, race ahead of it.
    h.publish_event(None, draft_event("held"));
    h.publish_event(
        None,
        Event::HarnessNotice(tau_proto::HarnessNotice {
            kind: "test.info".to_owned(),
            message: "second".to_owned(),
            level: tau_proto::NoticeLevel::Info,
            purpose: tau_proto::NoticePurpose::Diagnostic,
        }),
    );
    // Neither has committed yet — interception is in flight on the
    // first, the second is sitting in `deferred_publishes`.
    assert_eq!(h.runtime_io.event_log.next_seq(), baseline_seq);

    // Reply: pass-through. Both events should now commit, in order.
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass reply");

    let first = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("first event committed");
    assert_eq!(first.event, draft_event("held"));
    let second = h
        .runtime_io
        .event_log
        .get_next_from(first.seq.next())
        .expect("second event committed");
    assert!(matches!(
        &second.event,
        Event::HarnessNotice(info) if info.message == "second"
    ));
}

/// Regresses a rostra session failure where a parked unrelated event caused
/// routed-call tracking to clear before a deferred terminal report committed.
#[test]
fn deferred_tool_result_report_keeps_tracking_until_report_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let session_id = h.session_runtime.current_session_id.clone();
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .insert(session_id.clone());
    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "call-read".into();
    let tool_name = ToolName::new("read");

    let agent_id = h
        .ensure_agent_id_for_agent(&cid)
        .expect("default conversation has an agent id");
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call_id.clone(), cid.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        call_id.clone(),
        PendingTool {
            cancellable: true,
            name: tool_name.clone(),
            internal_name: tool_name.clone(),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.tool_routing
        .tool_runtime
        .pending_tool_providers
        .insert(call_id.clone(), crate::test_connection_id("tool-provider"));
    let _provider = connect_ready_configured_extension(
        &mut h,
        "tool-provider",
        "configured-tool-provider",
        tau_proto::ClientKind::Tool,
    );
    h.publish_for_agent(
        &cid,
        Event::ProviderResponseFinished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,

            agent_prompt_id: "sp-main"
                .parse::<tau_proto::AgentPromptId>()
                .expect("known-safe AgentPromptId must be valid"),
            agent_id: crate::parse_agent_id(&agent_id),
            output_items: vec![ContextItem::ToolCall(ToolCallItem {
                call_id: call_id.clone(),
                name: tool_name.clone(),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            })],
            stop_reason: tau_proto::ProviderStopReason::ToolCalls,
            error: None,
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            usage: None,
            originator: tau_proto::PromptOriginator::User,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    );

    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    h.publish_event(None, draft_event("held"));
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "draft publish should be parked in interception"
    );

    h.handle_extension_event(
        "tool-provider",
        TestProtocolItem::Event(Event::ToolResultReported(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.clone(),
            tool_name: tool_name.clone(),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("ok".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::Final,
            originator: tau_proto::PromptOriginator::User,

            display: None,
        })),
    )
    .expect("defer tool result");
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call_id),
        "tool call tracking must remain until the deferred report commits"
    );

    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("intercept reply");
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call_id),
        "post-commit terminal processing clears routed-call tracking"
    );

    let has_result = default_agent_branch(&h).iter().any(|entry| {
        matches!(
            entry,
            AgentEntry::ToolResults { items }
                if items.iter().any(|item|
                    item.call_id == call_id && item.status == ToolResultStatus::Success
                )
        )
    });
    assert!(
        has_result,
        "deferred tool.result must persist despite cleared call tracking"
    );
}

#[test]
fn interception_drop_of_must_pass_event_is_overridden() {
    // AgentPromptSubmitted is on the MUST_PASS list — even if an
    // interceptor returns Drop, the harness must publish the
    // original event (with a warn).
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let prompt = Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        inference_activation: true,
        agent_id,
        text: "hello".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::User,
        internal_kind: None,
        originator: tau_proto::PromptOriginator::User,
        submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
        display_name: None,
        ctx_id: None,
    });
    h.publish_event(None, prompt.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("must-pass event still committed despite Drop");
    assert_eq!(entry.event, prompt);
}

fn agent_started_event(role: &str) -> Event {
    Event::AgentStarted(tau_proto::AgentStarted {
        creator: Some(tau_proto::AgentCreator::default()),

        parent_agent: None,
        agent_id: tau_proto::AgentId::parse("agent-started-test").expect("agent id"),
        role: role.to_owned(),
        display_name: Some("Started Test".to_owned()),
        metadata: Vec::new(),
        ephemeral: false,
    })
}

fn persisted_agent_started_events(h: &Harness) -> Vec<Event> {
    h.session_runtime
        .agent_store
        .snapshot_agent_events_for_test("agent-started-test")
        .expect("agent.started durable log")
        .into_iter()
        .map(|entry| entry.event)
        .collect()
}

/// Ensures interceptors cannot drop agent creation facts now that
/// AgentStarted flows through the central publish/interception pipeline.
#[test]
fn interception_drop_of_agent_started_is_overridden() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::AGENT_STARTED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let started = agent_started_event("engineer");
    h.publish_event(None, started.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("agent.started still committed despite Drop");
    assert_eq!(entry.event, started);
    assert_eq!(persisted_agent_started_events(&h), vec![started]);
}

/// Ensures interceptors cannot rewrite immutable agent creation facts such as
/// the role attached to an AgentStarted event.
#[test]
fn interception_replacement_of_agent_started_publishes_original() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::AGENT_STARTED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let started = agent_started_event("engineer");
    h.publish_event(None, started.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(agent_started_event("reviewer")))),
        })),
    )
    .expect("replacement reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("agent.started committed");
    assert_eq!(entry.event, started);
    assert_eq!(persisted_agent_started_events(&h), vec![started]);
}

/// Accepted-visible interaction facts bind the monotonic live-routing update to
/// the same agent whose durable summary advances; interceptors must not
/// retarget that content-free fact.
#[test]
fn interception_cannot_retarget_user_interaction_fact() {
    let original = Event::AgentUserInteractionRecorded(tau_proto::AgentUserInteractionRecorded {
        agent_id: crate::parse_agent_id("agent-1"),
    });
    let replacement =
        Event::AgentUserInteractionRecorded(tau_proto::AgentUserInteractionRecorded {
            agent_id: crate::parse_agent_id("agent-2"),
        });

    assert!(
        crate::harness::interception::immutable_protected_fact_was_modified(
            &original,
            &replacement,
        )
    );
}

/// The only pre-materialization prompt terminal must survive interceptor drops
/// and retain its exact correlation and failure payload.
#[test]
fn prompt_failed_terminal_is_immutable_and_must_pass() {
    let original = Event::AgentPromptFailed(tau_proto::AgentPromptFailed {
        recalled: false,
        request_id: "create-1".to_owned(),
        agent_id: crate::parse_agent_id("agent-1"),
        ctx_id: "prompt-1".to_owned(),
        stage: tau_proto::AgentPromptFailureStage::Preprocessing,
        message: "failed to load skill".to_owned(),
    });
    let mut replacement = original.clone();
    let Event::AgentPromptFailed(failed) = &mut replacement else {
        unreachable!("prompt-failed fixture")
    };
    failed.ctx_id = "forged-prompt".to_owned();

    assert!(crate::harness::interception::event_must_pass_by_default(
        &original.name()
    ));
    assert!(
        crate::harness::interception::immutable_protected_fact_was_modified(
            &original,
            &replacement
        )
    );
    assert!(Harness::is_peer_forbidden_harness_fact(&original));
}

/// Settled-empty prompt rejection is harness-owned terminal authority that
/// interceptors and peers cannot drop, rewrite, or forge.
#[test]
fn prompt_rejected_terminal_is_immutable_and_must_pass() {
    let original = Event::AgentPromptRejected(tau_proto::AgentPromptRejected {
        class_index: None,
        agent_id: crate::parse_agent_id("agent-1"),
        message_class: tau_proto::PromptMessageClass::User,
        message: "no provider models".to_owned(),
    });
    let mut replacement = original.clone();
    let Event::AgentPromptRejected(rejected) = &mut replacement else {
        unreachable!("prompt-rejected fixture")
    };
    rejected.message = "forged terminal".to_owned();

    assert!(crate::harness::interception::event_must_pass_by_default(
        &original.name()
    ));
    assert!(
        crate::harness::interception::immutable_protected_fact_was_modified(
            &original,
            &replacement
        )
    );
    assert!(Harness::is_peer_forbidden_harness_fact(&original));
}

/// Ensures the initialization replacement and canonical projections
/// cannot be forged or rewritten before their runtime producers exist.
#[test]
fn discovery_canonical_events_are_protected() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let initialization_id = tau_proto::AgentInitializationId::parse("test-init")
        .expect("test identifier must be valid");
    let events = [
        Event::AgentInitializationContextSet(tau_proto::AgentInitializationContextSet {
            discovery_items: Vec::new(),
            discovery_revision: 0,
            discovery_refreshes: Vec::new(),
            discovery_diagnostics: Vec::new(),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: agent_id.clone(),
            agent_initialization_id: initialization_id.clone(),
            agents_message: None,
            effective_skills: Vec::new(),
            agents_files: Vec::new(),
        }),
        Event::HarnessAgentContextInitialized(tau_proto::HarnessAgentContextInitialized {
            discovery_revision: 0,
            discovery_refreshes: Vec::new(),
            discovery_diagnostics: Vec::new(),
            effective_skills: Vec::new(),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id,
            agent_initialization_id: initialization_id,
            listed_skills: Vec::new(),
            agents_files: Vec::new(),
        }),
        Event::HarnessSessionSkillsAvailable(tau_proto::HarnessSessionSkillsAvailable {
            session_id: h.session_runtime.current_session_id.clone(),
            skills: Vec::new(),
        }),
    ];

    for event in &events {
        assert!(Harness::is_peer_forbidden_harness_fact(event));
        assert!(crate::harness::interception::event_must_pass_by_default(
            &event.name()
        ));
        let mut replacement = event.clone();
        match &mut replacement {
            Event::AgentInitializationContextSet(value) => {
                value.session_id = "forged-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid");
            }
            Event::HarnessAgentContextInitialized(value) => {
                value.session_id = "forged-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid");
            }
            Event::HarnessSessionSkillsAvailable(value) => {
                value.session_id = "forged-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid");
            }
            _ => unreachable!("discovery scaffold fixture"),
        }
        assert!(
            crate::harness::interception::immutable_protected_fact_was_modified(
                event,
                &replacement,
            )
        );
    }

    connect_ready_configured_extension(
        &mut h,
        "configured-tool",
        "configured-tool",
        tau_proto::ClientKind::Tool,
    );
    connect_test_client_with_origin(
        &mut h,
        "attached-ui",
        tau_proto::ClientKind::Ui,
        ConnectionOrigin::Socket,
    );
    let baseline = h.runtime_io.event_log.next_seq();
    for event in &events {
        let emit = TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit::with_persist(
            event.clone(),
            event.defaults_to_persist(),
        )));
        h.handle_extension_event("configured-tool", emit.clone())
            .expect("configured extension forged event is ignored");
        h.handle_client_event("attached-ui", emit)
            .expect("attached UI forged event is ignored");
    }
    assert!(h.runtime_io.event_log.get_next_from(baseline).is_none());

    let interceptor = connect_test_tool(&mut h, "discovery-interceptor");
    for event in events {
        h.handle_extension_event(
            "discovery-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(event.name())],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register discovery interceptor");

        let baseline = h.runtime_io.event_log.next_seq();
        if matches!(event, Event::AgentInitializationContextSet(_)) {
            set_test_agent_context_wait(&mut h, cid.clone(), Default::default());
        }
        h.publish_event(None, event.clone());
        let (intercepted, _) = intercepted_payload(&interceptor);
        assert_eq!(intercepted, event);
        h.handle_extension_event(
            "discovery-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Drop,
            })),
        )
        .expect("drop is overridden");
        assert_eq!(
            h.runtime_io
                .event_log
                .get_next_from(baseline)
                .expect("must-pass event committed")
                .event,
            event
        );

        interceptor.lock().expect("interceptor frames").clear();
        let baseline = h.runtime_io.event_log.next_seq();
        if matches!(event, Event::AgentInitializationContextSet(_)) {
            set_test_agent_context_wait(&mut h, cid.clone(), Default::default());
        }
        h.publish_event(None, event.clone());
        let _ = intercepted_payload(&interceptor);
        let mut replacement = event.clone();
        match &mut replacement {
            Event::AgentInitializationContextSet(value) => {
                value.session_id = "forged-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid");
            }
            Event::HarnessAgentContextInitialized(value) => {
                value.session_id = "forged-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid");
            }
            Event::HarnessSessionSkillsAvailable(value) => {
                value.session_id = "forged-session"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid");
            }
            _ => unreachable!("discovery scaffold fixture"),
        }
        h.handle_extension_event(
            "discovery-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(replacement))),
            })),
        )
        .expect("same-variant mutation is rejected");
        assert_eq!(
            h.runtime_io
                .event_log
                .get_next_from(baseline)
                .expect("immutable event committed")
                .event,
            event
        );
        interceptor.lock().expect("interceptor frames").clear();
    }
}

/// Outer-turn accounting boundaries survive actual interception Drop and
/// replacement replies, while peer publication rejects both event families.
#[test]
fn outer_turn_accounting_facts_are_immutable_and_must_pass() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let interceptor = connect_test_tool(&mut h, "outer-turn-interceptor");
    h.handle_extension_event(
        "outer-turn-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::AGENT_OUTER_TURN_STARTED),
                EventSelector::Exact(tau_proto::EventName::AGENT_OUTER_TURN_FINISHED),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("first".to_owned()))
        .expect("dispatch first");
    let (started, persist) = intercepted_payload(&interceptor);
    assert!(persist);
    assert!(matches!(started, Event::AgentOuterTurnStarted(_)));
    h.handle_extension_event(
        "outer-turn-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop start");
    let prompt_id = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .in_flight_prompt
        .clone()
        .expect("first prompt continued after start");
    interceptor.lock().expect("interceptor frames").clear();
    h.handle_provider_response_finished(provider_text_response(
        &prompt_id,
        agent_id.clone(),
        "first done",
    ))
    .expect("finish first");
    let (finished, persist) = intercepted_payload(&interceptor);
    assert!(persist);
    assert!(matches!(finished, Event::AgentOuterTurnFinished(_)));
    let mut replacement = finished.clone();
    if let Event::AgentOuterTurnFinished(turn) = &mut replacement {
        turn.session_id = "forged-session"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid");
    }
    h.handle_extension_event(
        "outer-turn-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(replacement))),
        })),
    )
    .expect("replace finish");

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent records");
    assert!(records.iter().any(|record| record.event == started));
    assert!(records.iter().any(|record| record.event == finished));

    let record_count = records.len();
    for forged in [started, finished] {
        assert!(Harness::is_peer_forbidden_harness_fact(&forged));
        h.handle_extension_event(
            "outer-turn-interceptor",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit::with_persist(
                forged, true,
            ))),
        )
        .expect("forbidden peer emit is ignored");
    }
    assert_eq!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("records after peer emits")
            .len(),
        record_count,
        "peer-authored lifecycle facts must not reach durable admission"
    );
}

/// Visible UI acceptance durably records its content-free timestamp before the
/// corresponding prompt can remain parked in interception.
#[test]
fn parked_ui_prompt_has_committed_interaction_fact() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .and_then(|agent| agent.identity.agent_id.clone())
        .expect("agent id");
    let parsed_agent_id = crate::parse_agent_id(&agent_id);
    h.agent_runtime.agent_registry.navigation_modes.insert(
        parsed_agent_id.clone(),
        tau_proto::AgentNavigationMode::Suspended,
    );
    let observer = connect_test_client(&mut h, "interaction-observer", tau_proto::ClientKind::Ui);
    h.runtime_io
        .bus
        .set_subscriptions(
            &crate::test_connection_id("interaction-observer"),
            Vec::new(),
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_STATS_UPDATED,
            )],
        )
        .expect("observer subscription");
    observer.lock().expect("observer frames").clear();
    let _interceptor = connect_test_tool(&mut h, "interaction-interceptor");
    h.handle_extension_event(
        "interaction-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        tau_proto::UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: h.session_runtime.current_session_id.clone(),
            text: "park me".to_owned(),
            agent_id: parsed_agent_id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("accept visible prompt");

    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "prompt remains parked"
    );
    let interactions: Vec<_> = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(&agent_id)
        .expect("agent journal")
        .into_iter()
        .filter(|record| matches!(record.event, Event::AgentUserInteractionRecorded(_)))
        .collect();
    assert_eq!(interactions.len(), 1);
    assert_ne!(interactions[0].recorded_at.get(), 0);
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .navigation_modes
            .get(&parsed_agent_id),
        Some(&tau_proto::AgentNavigationMode::Active)
    );
    let active_stats = observer
        .lock()
        .expect("observer frames")
        .iter()
        .filter(|frame| {
            matches!(
                peel_inner_event(&frame.frame),
                Some(Event::AgentStatsUpdated(stats))
                    if stats.agent_id == parsed_agent_id
                        && stats.navigation_mode == tau_proto::AgentNavigationMode::Active
            )
        })
        .count();
    assert_eq!(
        active_stats, 1,
        "only the navigation snapshot may publish before prompt content remains parked"
    );
}

fn session_agent_loaded_event(h: &Harness, agent_id: AgentId) -> Event {
    Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
        main: false,
        agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
            .expect("test identifier must be valid"),

        session_id: h.session_runtime.current_session_id.clone(),
        agent_id,
        ephemeral: false,
    })
}

fn session_agent_unloaded_event(h: &Harness, agent_id: AgentId) -> Event {
    Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
        session_id: h.session_runtime.current_session_id.clone(),
        agent_id,
    })
}

/// Ensures interceptors cannot drop durable session membership load facts,
/// because resume state depends on the committed membership log matching live
/// delivery.
#[test]
fn interception_drop_of_session_agent_loaded_is_overridden() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::SESSION_AGENT_LOADED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let loaded = session_agent_loaded_event(&h, agent_id.clone());
    h.publish_event(None, loaded.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("session.agent_loaded still committed despite Drop");
    assert_eq!(entry.event, loaded);
    let membership = h
        .session_runtime
        .store
        .session(&h.session_runtime.current_session_id)
        .expect("session membership");
    assert!(membership.contains_agent(&agent_id));
}

/// Ensures interceptors cannot rewrite durable session membership unload facts,
/// preventing one agent's unload from being persisted as another agent's
/// unload.
#[test]
fn interception_replacement_of_session_agent_unloaded_publishes_original() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let replacement_cid = ensure_test_user_agent(&mut h);
    let replacement_agent_id = durable_agent_id_for_conversation(&h, &replacement_cid);
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::SESSION_AGENT_UNLOADED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let unloaded = session_agent_unloaded_event(&h, agent_id);
    h.publish_event(None, unloaded.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(session_agent_unloaded_event(
                &h,
                replacement_agent_id,
            )))),
        })),
    )
    .expect("replacement reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("session.agent_unloaded committed");
    assert_eq!(entry.event, unloaded);
    let events = h
        .session_runtime
        .store
        .session_events(&h.session_runtime.current_session_id)
        .expect("session events")
        .into_iter()
        .map(|entry| entry.event)
        .collect::<Vec<_>>();
    assert!(events.contains(&unloaded));
}

fn session_started_event(session_id: &str) -> Event {
    Event::SessionStarted(tau_proto::SessionStarted {
        session_id: session_id
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        reason: tau_proto::SessionStartReason::Initial,
    })
}

fn session_shutdown_event(session_id: &str) -> Event {
    Event::SessionShutdown(tau_proto::SessionShutdown {
        session_id: session_id
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
    })
}

fn agent_message_sent_event(message: &str) -> Event {
    Event::AgentMessageSent(tau_proto::AgentMessageSent {
        peer_address: None,
        review_recipient: None,
        message_id: tau_proto::AgentMessageId::parse("msg-intercept")
            .expect("test identifier must satisfy its grammar"),
        sender_id: tau_proto::AgentId::parse("agent-message-sender").expect("agent id"),
        recipient: tau_proto::AgentMessageRecipient::Agent {
            agent_id: tau_proto::AgentId::parse("agent-message-recipient").expect("agent id"),
        },
        kind: tau_proto::AgentMessageKind::Message,
        sender_notice: None,
        message: message.to_owned().into(),
    })
}

fn agent_message_received_event(sender_id: AgentId, recipient_id: AgentId) -> Event {
    Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
        delivery_delay: None,
        peer_address: None,
        intended_recipient: None,
        route_request: None,
        peer_review: None,
        message_id: tau_proto::AgentMessageId::parse("msg-intercept")
            .expect("test identifier must satisfy its grammar"),
        sender_id,
        sender_session_id: None,
        cli_origin: None,
        recipient_id,
        kind: tau_proto::AgentMessageKind::Message,
        watch_provider_status: None,
        watch_work_status: None,
        watch_long_wait: None,
        watch_lifecycle: None,
        sender_notice: None,
        recipient_notice: None,
        message: "hello".to_owned().into(),
    })
}

/// Ensures interceptors cannot drop session lifecycle facts required by
/// extensions and context providers for per-session setup.
#[test]
fn interception_drop_of_session_started_is_overridden() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::SESSION_STARTED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let started = session_started_event("session-lifecycle-original");
    h.publish_event(None, started.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("session.started still committed despite Drop");
    assert_eq!(entry.event, started);
}

/// Ensures interceptors cannot rewrite session shutdown facts used to flush or
/// drop extension-owned per-session state.
#[test]
fn interception_replacement_of_session_shutdown_publishes_original() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::SESSION_SHUTDOWN)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let shutdown = session_shutdown_event("session-lifecycle-original");
    h.publish_event(None, shutdown.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(session_shutdown_event(
                "session-lifecycle-replacement",
            )))),
        })),
    )
    .expect("replacement reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("session.shutdown committed");
    assert_eq!(entry.event, shutdown);
}

/// Final harness shutdown must force a withheld shutdown intercept through the
/// must-pass pipeline, and repeated cleanup must not commit another terminal.
#[test]
fn final_shutdown_forces_intercepted_terminal_exactly_once() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "shutdown-interceptor");
    h.handle_extension_event(
        "shutdown-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::SESSION_SHUTDOWN)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    h.shutdown_with_in_process_grace(Duration::ZERO)
        .expect("first shutdown");
    h.shutdown_with_in_process_grace(Duration::ZERO)
        .expect("repeated shutdown cleanup");

    let mut cursor = baseline_seq;
    let mut shutdowns = 0;
    while let Some(entry) = h.runtime_io.event_log.get_next_from(cursor) {
        cursor = entry.seq.next();
        shutdowns += usize::from(matches!(entry.event, Event::SessionShutdown(_)));
    }
    assert_eq!(shutdowns, 1);
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert!(h.runtime_io.publication.deferred.is_empty());
}

/// Ensures interceptors cannot drop harness-validated sender-side message
/// projections after recipient validation has already succeeded.
#[test]
fn interception_drop_of_agent_message_sent_is_overridden() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_SENT,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let sent = agent_message_sent_event("hello");
    h.publish_event(None, sent.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("agent.message_sent still committed despite Drop");
    assert_eq!(entry.event, sent);
}

/// Ensures interceptors cannot rewrite harness-validated recipient-side message
/// projections, including attempts to route the projection to another agent.
#[test]
fn interception_replacement_of_agent_message_received_publishes_original() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let sender_cid = ensure_test_user_agent(&mut h);
    let sender_id = durable_agent_id_for_conversation(&h, &sender_cid);
    let recipient_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let recipient_id = durable_agent_id_for_conversation(&h, &recipient_cid);
    let replacement_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let replacement_id = durable_agent_id_for_conversation(&h, &replacement_cid);
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let received = agent_message_received_event(sender_id.clone(), recipient_id);
    h.publish_event(None, received.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(agent_message_received_event(
                sender_id,
                replacement_id,
            )))),
        })),
    )
    .expect("replacement reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("agent.message_received committed");
    assert_eq!(entry.event, received);
}

fn tool_result_event(call_id: &str, text: &str) -> Event {
    Event::ToolResult(ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: call_id.into(),
        tool_name: ToolName::new("test_tool"),
        tool_type: tau_proto::ToolType::Function,
        result: CborValue::Text(text.to_owned()),
        provider_content: Vec::new(),
        kind: tau_proto::ToolResultKind::Final,
        originator: tau_proto::PromptOriginator::User,
        display: None,
    })
}

fn tool_cancelled_event(call_id: &str) -> Event {
    Event::ToolCancelled(tau_proto::ToolCancelled {
        output: None,
        captured_output: None,
        presentation: Default::default(),
        call_id: call_id.into(),
        tool_name: ToolName::new("test_tool"),
        tool_type: tau_proto::ToolType::Function,
        display: None,
    })
}

/// Ensures interceptors cannot rewrite terminal tool transcript facts, because
/// changing the call id would detach the completion from the requested tool
/// use.
#[test]
fn interception_replacement_of_tool_result_publishes_original() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_RESULT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let result = tool_result_event("call-original", "ok");
    h.publish_event(None, result.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(tool_result_event(
                "call-rewritten",
                "rewritten",
            )))),
        })),
    )
    .expect("replacement reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("tool.result committed");
    assert_eq!(entry.event, result);
}

/// Ensures interceptors cannot drop cancellation facts for terminal tool calls.
#[test]
fn interception_drop_of_tool_cancelled_is_overridden() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_CANCELLED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let cancelled = tool_cancelled_event("call-cancelled");
    h.publish_event(None, cancelled.clone());
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop reply");

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("tool.cancelled still committed despite Drop");
    assert_eq!(entry.event, cancelled);
}

/// Ensures a failed intercept-request delivery does not park the publish
/// pipeline forever and subsequent publishes still commit.
#[test]
fn failed_intercept_request_delivery_skips_interceptor_and_drains_publishes() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    connect_failing_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    let first = draft_event("first");
    let second = draft_event("second");
    h.publish_event(None, first.clone());
    h.publish_event(None, second.clone());

    assert!(h.runtime_io.publication.pending_intercept.is_none());
    let first_entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("first draft committed");
    assert_eq!(first_entry.event, first);
    let second_entry = h
        .runtime_io
        .event_log
        .get_next_from(first_entry.seq.next())
        .expect("second draft committed");
    assert_eq!(second_entry.event, second);
}

/// Disconnecting the responder is equivalent to `Pass(None)`: the original
/// publication commits and the interception FIFO drains instead of wedging.
#[test]
fn interception_disconnect_mid_reply_publishes_original() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let baseline_seq = h.runtime_io.event_log.next_seq();

    h.publish_event(None, draft_event("inflight"));
    // Disconnect before the interceptor replies. The harness should
    // treat this as Pass(None) and still commit the event.
    h.handle_disconnect(&crate::test_connection_id("interceptor"));

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(baseline_seq)
        .expect("event committed after disconnect");
    assert_eq!(entry.event, draft_event("inflight"));
}

/// A prompt parked in interception cannot dispatch against the pre-commit
/// branch; release first folds the user input, then creates a prompt containing
/// that exact committed message.
#[test]
fn interception_user_prompt_dispatch_waits_for_commit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let session_id = h.session_runtime.current_session_id.clone();
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .insert(session_id.clone());

    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");

    let cid = ensure_test_user_agent(&mut h);
    let head_before_dispatch = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .and_then(|c| c.identity.head);
    let prompts_before = prompt_created_count(&h);

    // Drive the user-prompt path. The publish parks in interception.
    h.dispatch_prompt_for_agent(&cid, "real question".to_owned())
        .expect("dispatch");

    // While the intercept is in flight: no agent prompt was minted,
    // c.head hasn't moved, and the deferred-dispatch queue contains
    // our cid.
    assert_eq!(
        prompt_created_count(&h),
        prompts_before,
        "agent dispatch must wait until the prompt commits"
    );
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .and_then(|c| c.identity.head),
        head_before_dispatch,
        "c.head must not advance while the prompt is parked"
    );
    assert!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                pending
                    .sync_head_for
                    .as_ref()
                    .is_some_and(|sync| sync.cid == cid && !sync.suppress_activation_dispatch)
            })
    );

    // Reply pass-through. Commit + react fires the deferred
    // dispatch, and the AgentPromptCreated is built from the
    // updated tree.
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("intercept reply");

    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert_eq!(
        prompt_created_count(&h),
        prompts_before + 1,
        "agent dispatch fires once the prompt commits"
    );
    let head_after = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .and_then(|c| c.identity.head)
        .expect("c.head advanced");
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let tau_proto::AgentHead::Node(head_after) =
        before_discovery_head(&h, &agent_id, tau_proto::AgentHead::Node(head_after))
    else {
        panic!("task head");
    };
    let entry = default_agent_node(&h, head_after);
    assert!(
        matches!(
            &entry.entry,
            AgentEntry::UserInput { items, .. }
                if matches!(
                    items.as_slice(),
                    [ContextItem::Message(MessageItem {
                        role: ContextRole::User,
                        content,
                        ..
                    })] if matches!(content.as_slice(), [ContentPart::Text { text }] if text == "real question")
                )
        ),
        "c.head points at the just-committed user prompt"
    );
}
/// Navigation queued behind an intercepted activation commits after that
/// activation, leaving its exact branch-owned obligation dormant until the
/// original activation node is reselected.
#[test]
fn intercepted_activation_navigation_keeps_original_branch_dormant() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let session_id = h.session_runtime.current_session_id.clone();
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .insert(session_id);
    h.config.selected_model = Some("echo/model".into());
    let _interceptor = connect_test_tool(&mut h, "interceptor-branch-activation");
    h.handle_extension_event(
        "interceptor-branch-activation",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);

    h.dispatch_prompt_for_agent(&cid, "branch A activation".to_owned())
        .expect("intercept activation");
    assert!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                pending
                    .sync_head_for
                    .as_ref()
                    .is_some_and(|sync| sync.cid == cid && !sync.suppress_activation_dispatch)
            })
    );
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: agent_id.clone(),
            head: tau_proto::AgentHead::Root,
        }),
    );
    h.handle_extension_event(
        "interceptor-branch-activation",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit activation then navigation");

    let activation_node = default_agent_tree(&h)
        .nodes()
        .iter()
        .find(|node| {
            matches!(
                &node.entry,
                AgentEntry::UserInput { items, .. }
                    if items.iter().any(|item| {
                        matches!(
                            item,
                            ContextItem::Message(MessageItem { content, .. })
                                if content.iter().any(|part| {
                                    matches!(
                                        part,
                                        ContentPart::Text { text }
                                            if text == "branch A activation"
                                    )
                                })
                        )
                    })
            )
        })
        .map(|node| node.id)
        .expect("activation node");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid].identity.head,
        None
    );
    assert_eq!(prompt_created_count(&h), 0);
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .activation_dispatch,
        crate::agent::ActivationDispatchState::None
    ));
    assert_eq!(h.runtime_io.publication.idle_dispatches.len(), 1);

    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id,
            head: tau_proto::AgentHead::Node(activation_node),
        }),
    );
    assert_eq!(prompt_created_count(&h), 1);
    assert!(h.runtime_io.publication.idle_dispatches.is_empty());
}

/// Two intercepted same-agent activations separated onto sibling branches
/// retain two precommit tokens and become independent branch-owned obligations.
#[test]
fn intercepted_sibling_activations_retain_distinct_obligations() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let session_id = h.session_runtime.current_session_id.clone();
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .insert(session_id);
    h.config.selected_model = Some("echo/model".into());
    let _interceptor = connect_test_tool(&mut h, "interceptor-sibling-activations");
    h.handle_extension_event(
        "interceptor-sibling-activations",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);

    h.dispatch_prompt_for_agent(&cid, "branch A activation".to_owned())
        .expect("intercept branch A");
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: agent_id.clone(),
            head: tau_proto::AgentHead::Root,
        }),
    );
    h.dispatch_prompt_for_agent(&cid, "branch B activation".to_owned())
        .expect("queue branch B");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    assert!(
        h.runtime_io
            .publication
            .deferred
            .iter()
            .any(|publish| matches!(
                publish.event(),
                Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                    inference_activation: true,
                    text,
                    ..
                }) if text == "branch B activation"
            ))
    );

    h.handle_extension_event(
        "interceptor-sibling-activations",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit branch A and park branch B");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    assert_eq!(h.runtime_io.publication.idle_dispatches.len(), 1);
    h.handle_extension_event(
        "interceptor-sibling-activations",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit branch B");

    let nodes = default_agent_tree(&h)
        .nodes()
        .iter()
        .filter_map(|node| match &node.entry {
            AgentEntry::UserInput { items, .. } => items.iter().find_map(|item| match item {
                ContextItem::Message(MessageItem { content, .. }) => {
                    content.iter().find_map(|part| match part {
                        ContentPart::Text { text }
                            if text == "branch A activation" || text == "branch B activation" =>
                        {
                            Some((text.clone(), node.id))
                        }
                        _ => None,
                    })
                }
                _ => None,
            }),
            _ => None,
        })
        .collect::<std::collections::HashMap<_, _>>();
    let branch_a = nodes["branch A activation"];
    let branch_b = nodes["branch B activation"];
    assert_ne!(branch_a, branch_b);
    let branch_b_prompt = read_nth_prompt_created(&h, 0);
    assert_eq!(
        before_discovery_head(
            &h,
            &agent_id,
            h.selected_head_for_agent(&cid).expect("head")
        ),
        tau_proto::AgentHead::Node(branch_b)
    );
    assert_eq!(h.runtime_io.publication.idle_dispatches.len(), 1);
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::AgentInferenceDispatchStarted(started)
            if started.agent_prompt_id == branch_b_prompt.agent_prompt_id
                && before_discovery_head(&h, &agent_id, started.through) == tau_proto::AgentHead::Node(branch_b)
    )));

    h.handle_provider_response_finished(provider_text_response(
        &branch_b_prompt.agent_prompt_id,
        agent_id.clone(),
        "branch B complete",
    ))
    .expect("finish branch B");
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id,
            head: tau_proto::AgentHead::Node(branch_a),
        }),
    );
    assert_eq!(prompt_created_count(&h), 2);
    let branch_a_prompt = read_nth_prompt_created(&h, 1);
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::AgentInferenceDispatchStarted(started)
            if started.agent_prompt_id == branch_a_prompt.agent_prompt_id
                && before_discovery_head(&h, &started.agent_id, started.through) == tau_proto::AgentHead::Node(branch_a)
    )));
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert!(h.runtime_io.publication.idle_dispatches.is_empty());
}

/// An activating fact rejected by the agent journal leaves no detached
/// activation ownership without fail-stopping later semantic work.
#[test]
fn rejected_activating_append_leaves_no_stale_dispatch() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let mut h = quiet_provider_harness(&state_dir).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    reject_next_semantic_admission(&h);
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id: agent_id.clone(),
            text: "rejected activation".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    assert!(h.runtime_io.publication.idle_dispatches.is_empty());
    let conv = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .expect("agent");
    assert!(
        conv.dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != "rejected activation" && !prompt.is_loop_guard())
    );
    assert_eq!(conv.execution.loop_guard.consecutive_tool_failures(), 0);
    assert!(!conv.execution.loop_guard.stop_automatic_continuation());
    assert!(h.tool_routing.tool_runtime.pending_tools.is_empty());
    assert!(h.tool_routing.tool_runtime.tool_agents.is_empty());
    assert!(
        h.tool_routing
            .tool_runtime
            .peer_internal_tool_agents
            .is_empty()
    );

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("committed activation".to_owned()))
        .expect("dispatch later activation");
    assert!(h.runtime_io.publication.idle_dispatches.is_empty());
    assert_eq!(prompt_created_count(&h), 1);
}

#[test]
fn interception_mutating_prompt_reaches_agent() {
    // End-to-end check that mirrors the test-dummy's "Tao → Tau"
    // correction flow: an interceptor replies with
    // `Pass(Some(modified))` and the agent receives the modified
    // text in its message list. Verifies the full chain (intercept
    // request → reply with mutation → fold of mutated event →
    // c.head sync → agent dispatch with up-to-date branch) end-to-
    // end.
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let session_id = h.session_runtime.current_session_id.clone();
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .insert(session_id.clone());

    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");

    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, "I love Tao".to_owned())
        .expect("dispatch");

    // Interceptor replies with the mutated event.
    let agent_id = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .and_then(|conv| conv.identity.agent_id.as_ref())
        .expect("prompt publish assigned an agent id")
        .clone();
    let mutated = Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
        internal_content: None,
        delayed: false,
        inference_activation: true,
        agent_id: crate::parse_agent_id(&agent_id),
        text: "I love Tau".to_owned(),
        trusted_internal_spans: Vec::new(),
        message_class: tau_proto::PromptMessageClass::User,
        internal_kind: None,
        originator: tau_proto::PromptOriginator::User,
        submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
        display_name: None,
        ctx_id: None,
    });
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(mutated))),
        })),
    )
    .expect("intercept reply");

    // The committed user message reflects the *mutated* text — and
    // c.head points at it (see `interception_user_prompt_dispatch_
    // waits_for_commit` for the dispatch-side assertion).
    let head = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .and_then(|c| c.identity.head)
        .expect("c.head advanced");
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let tau_proto::AgentHead::Node(head) =
        before_discovery_head(&h, &agent_id, tau_proto::AgentHead::Node(head))
    else {
        panic!("task head");
    };
    let entry = default_agent_node(&h, head);
    assert!(
        matches!(
            &entry.entry,
            AgentEntry::UserInput { items, .. }
                if matches!(
                    items.as_slice(),
                    [ContextItem::Message(MessageItem {
                        role: ContextRole::User,
                        content,
                        ..
                    })] if matches!(content.as_slice(), [ContentPart::Text { text }] if text == "I love Tau")
                )
        ),
        "the agent will see the *interceptor-mutated* text, not the user's typo"
    );
}

#[test]
fn publish_for_agent_does_not_emit_navigate_tree() {
    // Phase 4: cross-conversation publishes used to bounce
    // `tree.head()` via a `UiNavigateTree` event before folding the
    // real event. With explicit-parent folds in
    // `AgentTree::apply_event_at`, the bounce is gone — the harness
    // stamps the conversation's `head` directly.
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let session_id = h.session_runtime.current_session_id.clone();
    h.prompt_coordination
        .context_discovery
        .initialized_sessions
        .insert(session_id.clone());

    let baseline_seq = h.runtime_io.event_log.next_seq();
    let cid = ensure_test_user_agent(&mut h);

    // Two prompts in a row on the same conversation. Either would
    // historically have caused `publish_for_agent_from` to
    // bounce `tree.head()` via `UiNavigateTree`.
    h.dispatch_prompt_for_agent(&cid, "first".to_owned())
        .expect("first dispatch");
    h.dispatch_prompt_for_agent(&cid, "second".to_owned())
        .expect("second dispatch");

    let mut navigates = 0;
    let mut user_msgs = 0;
    let mut id = baseline_seq;
    while let Some(entry) = h.runtime_io.event_log.get_next_from(id) {
        match &entry.event {
            Event::UiNavigateTree(_) => navigates += 1,
            Event::AgentPromptSubmitted(_) => user_msgs += 1,
            _ => {}
        }
        id = entry.seq.next();
    }
    assert_eq!(
        navigates, 0,
        "cross-conversation publishes must not emit UiNavigateTree anymore"
    );
    assert_eq!(user_msgs, 2);
}

#[test]
fn interception_disconnect_clears_registration() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");
    h.handle_disconnect(&crate::test_connection_id("interceptor"));
    let after_disconnect_seq = h.runtime_io.event_log.next_seq();

    h.publish_event(None, draft_event("not intercepted"));

    let entry = h
        .runtime_io
        .event_log
        .get_next_from(after_disconnect_seq)
        .expect("event reaches log");
    assert_eq!(entry.event, draft_event("not intercepted"));
}

#[test]
fn agent_metadata_set_and_unset_events_are_interceptable() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let interceptor = connect_test_tool(&mut h, "metadata-interceptor");
    h.handle_extension_event(
        "metadata-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_SET),
                EventSelector::Exact(tau_proto::EventName::AGENT_METADATA_UNSET),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");

    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let key = tau_proto::AgentMetadataKey::new("ext_core-shell_cwd");
    let set = Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
        agent_id: agent_id.clone(),
        key: key.clone(),
        value: CborValue::Text("/tmp".to_owned()),
        mutation_id: Some(
            tau_proto::AgentMetadataMutationId::parse("mutation-1").expect("mutation id"),
        ),
        inheritable: true,
    });
    h.publish_event(None, set.clone());
    let (event, persist) = intercepted_payload(&interceptor);
    assert_eq!(event, set);
    assert!(persist, "metadata set must be durable by default");
    h.handle_extension_event(
        "metadata-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(Event::AgentMetadataSet(
                tau_proto::AgentMetadataSet {
                    agent_id: tau_proto::AgentId::parse("rewritten-agent").expect("agent id"),
                    key: tau_proto::AgentMetadataKey::new("rewritten-key"),
                    value: CborValue::Text("/rewritten".to_owned()),
                    mutation_id: None,
                    inheritable: false,
                },
            )))),
        })),
    )
    .expect("pass set");
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::AgentMetadataSet(committed)
            if committed.value == CborValue::Text("/rewritten".to_owned())
                && committed.agent_id == agent_id
                && committed.key == key
                && committed.inheritable
                && committed.mutation_id.as_ref().is_some_and(|id| id.as_str() == "mutation-1")
    )));

    interceptor.lock().expect("events").clear();
    let must_pass = Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
        agent_id: agent_id.clone(),
        key: key.clone(),
        value: CborValue::Text("/must-pass".to_owned()),
        mutation_id: Some(
            tau_proto::AgentMetadataMutationId::parse("mutation-2").expect("mutation id"),
        ),
        inheritable: true,
    });
    h.publish_event(None, must_pass.clone());
    let _ = intercepted_payload(&interceptor);
    h.handle_extension_event(
        "metadata-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop tokened set");
    assert!(event_log_events(&h).contains(&must_pass));

    interceptor.lock().expect("events").clear();
    let unset = Event::AgentMetadataUnset(tau_proto::AgentMetadataUnset { agent_id, key });
    h.publish_event(None, unset.clone());
    let (event, persist) = intercepted_payload(&interceptor);
    assert_eq!(event, unset);
    assert!(persist, "metadata unset must be durable by default");

    h.shutdown().expect("shutdown");
}

#[test]
fn invalid_metadata_interceptor_replacements_fall_back_to_original() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let _interceptor = connect_test_tool(&mut h, "metadata-rewriter");
    h.handle_extension_event(
        "metadata-rewriter",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_METADATA_SET,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept registration");

    let original = Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
        agent_id: agent_id.clone(),
        key: tau_proto::AgentMetadataKey::new("valid"),
        value: CborValue::Text("ok".to_owned()),
        mutation_id: None,
        inheritable: true,
    });
    h.publish_event(None, original.clone());
    let replacement = Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
        agent_id,
        key: tau_proto::AgentMetadataKey::new("too-large"),
        value: CborValue::Bytes(vec![0; tau_proto::MAX_AGENT_METADATA_VALUE_BYTES + 1]),
        mutation_id: None,
        inheritable: true,
    });
    h.handle_extension_event(
        "metadata-rewriter",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(replacement))),
        })),
    )
    .expect("replace with invalid metadata");

    let events = event_log_events(&h);
    assert!(events.iter().any(|event| event == &original));
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::AgentMetadataSet(set) if set.key.as_str() == "too-large"
    )));

    h.shutdown().expect("shutdown");
}

/// A standalone start parked before commit owns the compact request model even
/// if model selection changes before its post-commit provider dispatch.
#[test]
fn intercepted_compaction_start_pins_materialized_model() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = echo_harness(tmp.path()).expect("harness");
    add_second_test_model(&mut h);
    let cid = ensure_test_user_agent(&mut h);
    let evidence_prompt = establish_exact_provider_usage(&mut h, &cid, 1);
    {
        let info = h
            .provider_runtime
            .model_info
            .get_mut(&tau_proto::ModelId::from("echo/model"))
            .expect("model");
        info.supports_standalone_compaction = true;
        info.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(1));
        let agent = h
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.execution.context_input_tokens = Some(tau_proto::TokenCount::new(1));
        agent.execution.context_usage_head = agent.identity.head;
        agent.execution.context_usage_model = Some("echo/model".into());
    }
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id,
            text: "compactable prefix".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    let interceptor = connect_test_tool(&mut h, "compact-model-owner");
    h.handle_extension_event(
        "compact-model-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_STANDALONE_COMPACTION_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");

    let cut = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .map(tau_proto::AgentHead::Node)
        .expect("compactable prefix");
    publish_exact_automatic_start(
        &mut h,
        &cid,
        cut,
        "echo/model".into(),
        "ct-intercept-model",
        "ap-intercept-model",
        evidence_prompt,
    );
    let (parked, _) = intercepted_payload(&interceptor);
    let Event::AgentStandaloneCompactionStarted(started) = parked else {
        panic!("compaction start intercepted");
    };
    assert_eq!(started.model, tau_proto::ModelId::from("echo/model"));
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some("other/model".into());
    h.handle_extension_event(
        "compact-model-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release start");

    let prompt = read_nth_prompt_created(&h, 1);
    assert_eq!(prompt.agent_prompt_id, started.compact_prompt_id);
    assert_eq!(prompt.model, started.model);
    assert_eq!(
        prompt.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    h.shutdown().expect("shutdown");
}

/// A successful standalone compaction binds its continuation to the final
/// steer publication, so interception cannot let the checkpoint overtake and
/// omit that activating input.
#[test]
fn intercepted_compaction_completion_steer_precedes_continuation_checkpoint() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let evidence_prompt = establish_exact_provider_usage(&mut h, &cid, 1);
    {
        let info = h
            .provider_runtime
            .model_info
            .get_mut(&tau_proto::ModelId::from("test/model"))
            .expect("model");
        info.supports_standalone_compaction = true;
        info.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(1));
        let agent = h
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.execution.context_input_tokens = Some(tau_proto::TokenCount::new(1));
        agent.execution.context_usage_head = agent.identity.head;
        agent.execution.context_usage_model = Some("test/model".into());
    }
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id,
            text: "completion prefix".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    let activation_cut = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .map(tau_proto::AgentHead::Node)
        .expect("completion prefix");
    publish_exact_automatic_start(
        &mut h,
        &cid,
        activation_cut,
        "test/model".into(),
        "ct-intercept-completion",
        "ap-intercept-completion",
        evidence_prompt,
    );
    let compact_prompt = read_nth_prompt_created(&h, 1);
    let transaction_id = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some(started.transaction_id),
            _ => None,
        })
        .expect("standalone transaction");

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .pending_prompts
        .extend([
            PendingPrompt::user("first steer after compaction".to_owned()),
            PendingPrompt::user("final steer after compaction".to_owned()),
        ]);
    let interceptor = connect_test_tool(&mut h, "completion-steer-owner");
    h.handle_extension_event(
        "completion-steer-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register steer interceptor");
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .standalone_compaction_threshold = Some(tau_proto::TokenCount::new(u64::MAX));

    h.handle_provider_response_finished(provider_text_response(
        &compact_prompt.agent_prompt_id,
        compact_prompt.agent_id.clone(),
        "summary",
    ))
    .expect("accept compact response");
    let (parked, _) = intercepted_payload(&interceptor);
    assert!(matches!(
        parked,
        Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
            internal_content: None,
            delayed: false,
            ref text, ..
        })
            if text == "first steer after compaction"
    ));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentInferenceDispatchStarted(started)
                    if started.transaction_id.as_ref() == Some(&transaction_id)
            ))
            .count(),
        0,
        "the continuation checkpoint must wait for the exact steer commit"
    );
    assert_eq!(prompt_created_count(&h), 2);
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: compact_prompt.agent_id.clone(),
            head: tau_proto::AgentHead::Root,
        }),
    );

    h.handle_extension_event(
        "completion-steer-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release first steer");
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|pending| &pending.event),
        Some(Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
            internal_content: None,
            delayed: false,
            text, ..
        }))
            if text == "final steer after compaction"
    ));
    assert_eq!(prompt_created_count(&h), 2);
    assert!(!event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::AgentInferenceDispatchStarted(started)
            if started.transaction_id.as_ref() == Some(&transaction_id)
    )));
    h.handle_extension_event(
        "completion-steer-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release final steer");
    let checkpoint = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentInferenceDispatchStarted(started)
                if started.transaction_id.as_ref() == Some(&transaction_id) =>
            {
                Some(started)
            }
            _ => None,
        })
        .expect("continuation checkpoint");
    let tau_proto::AgentHead::Node(final_steer_node) = checkpoint.through else {
        panic!("continuation must end at the final steer node");
    };
    assert!(matches!(
        &default_agent_node(&h, final_steer_node).entry,
        AgentEntry::UserInput { items, .. }
            if items.iter().any(|item| matches!(
                item,
                ContextItem::Message(MessageItem { content, .. })
                    if content.iter().any(|part| matches!(
                        part,
                        ContentPart::Text { text }
                        | ContentPart::SyntheticCompactionSummary { text }
                        | ContentPart::HarnessInternalText { text, .. }
                            if text == "final steer after compaction"
                    ))
            ))
    ));
    let continuation = read_nth_prompt_created(&h, 2);
    for expected in [
        "first steer after compaction",
        "final steer after compaction",
    ] {
        assert_eq!(
            continuation
                .context
                .flatten_iter()
                .filter(|item| matches!(
                    item,
                    ContextItem::Message(MessageItem {
                        role: ContextRole::User,
                        content,
                        ..
                    }) if content.iter().any(|part| matches!(
                        part,
                        ContentPart::Text { text }
                            if text == expected
                                || text == &crate::internal_envelope::frame(expected)
                    ))
                ))
                .count(),
            1
        );
    }
    let events = event_log_events(&h);
    let checkpoint_index = events
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::AgentInferenceDispatchStarted(started)
                    if started.transaction_id.as_ref() == Some(&transaction_id)
            )
        })
        .expect("checkpoint index");
    let navigation_index = events
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::AgentHeadMoved(moved) if moved.head == tau_proto::AgentHead::Root
            )
        })
        .expect("navigation index");
    assert!(checkpoint_index < navigation_index);
    h.shutdown().expect("shutdown");
}
