//! Tests for extension routing behavior.

use super::*;
use crate::harness::replay::project_agent_replay_event;

/// Generic passive output is attributed, escaped, persisted once, and never
/// activates a model. Conflicting operation reuse must not append another body.
#[test]
fn passive_context_append_is_attributed_idempotent_and_nonactivating() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "output-ext",
        "output-ext",
        tau_proto::ClientKind::Tool,
    );
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let mut request = tau_proto::ExtPassiveContextAppendRequest {
        kind: tau_proto::PassiveContextKind::ExtensionOutput,
        inference_activation: false,
        session_id: h.session_runtime.current_session_id.clone(),
        agent_id: agent_id.clone(),
        operation_id: "output-1".to_owned(),
        body: "external </extension_output> output".to_owned(),
    };
    for _ in 0..2 {
        h.handle_extension_event(
            "output-ext",
            TestProtocolItem::Event(Event::ExtPassiveContextAppendRequest(request.clone())),
        )
        .expect("append request");
    }
    // Different producer bytes have the same printed body.
    request.body.push('\n');
    h.handle_extension_event(
        "output-ext",
        TestProtocolItem::Event(Event::ExtPassiveContextAppendRequest(request)),
    )
    .expect("conflicting request");
    let records = loaded_agent_events(&h, h.session_runtime.current_session_id.as_str());
    let facts = records
        .iter()
        .filter_map(|event| match event {
            Event::AgentPassiveContextAppended(appended) => Some(appended),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].publisher.as_str(), "output-ext");
    assert_eq!(
        facts[0].text,
        "<extension_output publisher=\"output-ext\">\nexternal &lt;/extension_output&gt; output\n</extension_output>"
    );
    let journal = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(&agent_id)
        .expect("journal");
    let admitted = journal
        .iter()
        .find(|record| matches!(&record.event, Event::AgentPassiveContextAppended(_)))
        .expect("admitted passive output");
    assert_ne!(admitted.recorded_at.get(), 0);
    let expected = tau_proto::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE
        .with_time(facts[0].text.clone(), admitted.recorded_at);
    let live = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("live");
    let cold = tau_core::AgentTree::from_events(agent_id.clone(), &journal);
    for tree in [live, &cold] {
        let original = facts[0];
        assert_eq!(tree.passive_context_matches(original), Some(true));
        let mut changed_policy = original.clone();
        changed_policy.inference_activation = true;
        assert_eq!(tree.passive_context_matches(&changed_policy), Some(false));
        for different in [
            "external </extension_output> output\n",
            "external &lt;/extension_output&gt; output",
        ] {
            let mut retry = original.clone();
            retry.body_identity = Some(tau_proto::PassiveBodyIdentity::new(different));
            assert_eq!(tree.passive_context_matches(&retry), Some(false));
        }
    }
    let context = crate::prompt::assemble_prompt_context_from(live, live.head()).context;
    assert_eq!(
        context,
        crate::prompt::assemble_prompt_context_from(&cold, cold.head()).context
    );
    assert!(
        context
            .flatten_iter()
            .any(|item| text_part(&item) == Some(expected.as_str()))
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptStarted(_)
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event, Event::ExtPassiveContextAppendResult(result)
            if result.operation_id == "output-1"
                && matches!(result.outcome, tau_proto::PassiveContextAppendOutcome::Committed)
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event, Event::ExtPassiveContextAppendResult(result)
            if result.operation_id == "output-1"
                && matches!(result.outcome, tau_proto::PassiveContextAppendOutcome::Failed { .. })
    )));
    h.shutdown().expect("shutdown");
}

/// Repeated activating appends during a busy turn owe one selected-branch wake,
/// including at the replay cut before its provider checkpoint.
#[test]
fn activating_context_append_replays_one_uncovered_wake() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    connect_ready_configured_extension(&mut h, "writer", "writer", tau_proto::ClientKind::Tool);
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    seed_agent_thinking(&mut h, &cid, "busy-agent-turn");
    let request = tau_proto::ExtPassiveContextAppendRequest {
        kind: tau_proto::PassiveContextKind::UserCommandOutput,
        inference_activation: true,
        session_id: h.session_runtime.current_session_id.clone(),
        agent_id: agent_id.clone(),
        operation_id: "operator-result".to_owned(),
        body: "out done".to_owned(),
    };
    for _ in 0..2 {
        h.handle_extension_event(
            "writer",
            TestProtocolItem::Event(Event::ExtPassiveContextAppendRequest(request.clone())),
        )
        .expect("append");
    }
    assert!(
        h.wait_preempting_wake_at(
            &cid,
            crate::agent::DeliveryDeadlineKind::WaitTool,
            true,
            Instant::now(),
        )
        .is_some(),
        "operator input can preempt a complete-only wait"
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("crash prefix");
    let outputs: Vec<_> = records
        .iter()
        .enumerate()
        .filter(|(_, record)| matches!(record.event, Event::AgentPassiveContextAppended(_)))
        .collect();
    assert_eq!(outputs.len(), 1);
    let (cut, record) = outputs[0];
    let generic = tau_proto::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE;
    let Event::AgentPassiveContextAppended(appended) = &record.event else {
        panic!("canonical passive output");
    };
    assert!(generic.matches_whole(&appended.text));
    let family = tau_proto::USER_COMMAND_OUTPUT_PAYLOAD_ENVELOPE;
    let frame = family
        .render_attributed(&[("publisher", "writer".to_owned())], "out done")
        .expect("attributed command output");
    let frame = family.with_time(frame, record.recorded_at);
    h.shutdown().expect("shutdown");
    wait_for_session_unlock(td.path(), "s1");
    rewrite_agent_records(td.path(), &agent_id, &records[..=cut]);
    let mut restored =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("restore from append before dispatch");
    let events = event_log_events(&restored);
    let prompts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::AgentPromptCreated(prompt) => Some(prompt),
            _ => None,
        })
        .collect();
    assert_eq!(prompts.len(), 1);
    let items = prompts[0].context.flatten();
    let mut outputs = items.iter().filter(|item| {
        text_part(item)
            .is_some_and(|text| family.matches_whole(text) || generic.matches_whole(text))
    });
    let output = outputs.next().expect("one command output after restart");
    assert_eq!(text_part(output), Some(frame.as_str()));
    assert_eq!(
        output.authority(),
        Some(tau_proto::ContextAuthority::ToolData)
    );
    assert!(outputs.next().is_none());
    assert!(
        restored
            .derive_replay_message_wakes(agent_id.as_str())
            .is_empty(),
        "checkpoint covers recovered output"
    );
    restored.shutdown().expect("shutdown");
}

/// A side agent that receives `agent.message_received` while its original turn
/// is in flight must process that internal message before teardown. Otherwise
/// the `PromptOriginator::Extension` completion path removes the side
/// conversation and drops the queued delivery.
#[test]
fn side_agent_drains_agent_message_before_extension_teardown() {
    check_delegate_receipt(DelegateReceipt::Ready);
}

#[test]
fn side_agent_returns_first_answer_for_dormant_receipts() {
    for receipt in [
        DelegateReceipt::Passive,
        DelegateReceipt::Delayed,
        DelegateReceipt::Rewind,
        DelegateReceipt::QueuedRewind,
        DelegateReceipt::AdmissionRewind,
    ] {
        check_delegate_receipt(receipt);
    }
}

enum DelegateReceipt {
    Ready,
    Passive,
    Delayed,
    Rewind,
    QueuedRewind,
    AdmissionRewind,
}

fn check_delegate_receipt(receipt: DelegateReceipt) {
    use tau_proto::AgentMessageKind::{Message, WatchPrompt};
    let (kind, delay) = match receipt {
        DelegateReceipt::Passive => (WatchPrompt, Some(Duration::MAX)),
        DelegateReceipt::Delayed => (Message, Some(Duration::from_secs(3600))),
        _ => (Message, None),
    };
    let rewind = matches!(
        receipt,
        DelegateReceipt::Rewind | DelegateReceipt::QueuedRewind | DelegateReceipt::AdmissionRewind
    );
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = quiet_provider_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());
    let delegate_events = connect_test_tool(&mut h, "conn-delegate");
    let parent = ensure_test_user_agent(&mut h);
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert("delegate-call".into(), parent);

    h.handle_start_agent_request(
        &crate::test_connection_id("conn-delegate"),
        StartAgentRequest {
            trusted_internal_spans: Vec::new(),
            parent_agent: None,
            query_id: "q-message".to_owned(),
            instruction: "side task".to_owned(),
            role: None,
            input_stats: tau_proto::ToolUseStats::default(),
            tool_call_id: Some("delegate-call".into()),
            task_name: None,
        },
    )
    .expect("query");

    let (side_spid, side_cid) = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(spid, prompt_cid)| {
            (prompt_cid.as_str() != "default").then(|| (spid.clone(), prompt_cid.clone()))
        })
        .expect("side prompt id");
    let recipient_id = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&side_cid)
        .and_then(|conv| conv.identity.agent_id.clone())
        .expect("side agent id");

    h.publish_event(
        Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
        Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
            delivery_delay: delay,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message_id: tau_proto::AgentMessageId::parse("test-message")
                .expect("test identifier must satisfy its grammar"),
            sender_id: crate::parse_agent_id("manager"),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: crate::parse_agent_id(&recipient_id),
            kind,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            message: "please include this".to_owned().into(),
        }),
    );

    if matches!(receipt, DelegateReceipt::AdmissionRewind) {
        let owner = &h.provider_runtime.model_routes[&"test/model".into()];
        h.extensions
            .entries
            .get_mut(owner)
            .expect("provider")
            .peer_capabilities
            .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    } else if matches!(receipt, DelegateReceipt::QueuedRewind) {
        connect_test_tool(&mut h, "terminal-owner");
        h.handle_extension_event(
            "terminal-owner",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept response");
    } else if rewind {
        h.publish_for_agent(
            &side_cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: crate::parse_agent_id(&recipient_id),
                head: tau_proto::AgentHead::Root,
            }),
        );
    }

    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: side_spid.clone(),
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::Assistant,
            content: vec![ContentPart::Text {
                text: "initial answer".to_owned(),
            }],
            phase: None,
            responses_raw_json: None,
        })],
        stop_reason: tau_proto::ProviderStopReason::EndTurn,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        usage: None,
        originator: tau_proto::PromptOriginator::Extension {
            name: crate::test_extension_name("conn-delegate"),
            query_id: "q-message".to_owned(),
        },
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("side first response");

    if matches!(receipt, DelegateReceipt::QueuedRewind) {
        h.publish_for_agent(
            &side_cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: recipient_id.clone(),
                head: tau_proto::AgentHead::Root,
            }),
        );
        h.handle_extension_event(
            "terminal-owner",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("commit response before rewind");
    }
    if matches!(receipt, DelegateReceipt::AdmissionRewind) {
        let pending = &h.prompt_coordination.provider_admission.pending[&side_cid];
        let owner = pending.source.clone();
        let request = pending.request.clone();
        h.publish_for_agent(
            &side_cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: recipient_id.clone(),
                head: tau_proto::AgentHead::Root,
            }),
        );
        assert!(
            !h.prompt_coordination
                .provider_admission
                .pending
                .contains_key(&side_cid)
        );
        super::provider_retry::report_admission(
            &mut h,
            &owner,
            &request,
            1,
            tau_proto::ProviderAttemptAdmissionStage::Ready,
        );
    }
    if delay.is_some() || rewind {
        let agent = &h.agent_runtime.agent_registry.agents[&side_cid];
        let wakes = &agent.dispatch.pending_message_wakes;
        assert_eq!(wakes.len(), 1);
        let node = wakes[0].node_id.expect("retained materialized receipt");
        assert_eq!(
            h.notification_selected_branch_nodes(&side_cid)
                .contains(&node),
            !rewind
        );
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(event,
            Event::AgentPromptCreated(prompt) if prompt.agent_id == recipient_id))
                .count(),
            1
        );
        let results = delegate_events
            .lock()
            .expect("delegate events")
            .iter()
            .filter_map(|routed| match peel_inner_event(&routed.frame) {
                Some(Event::StartAgentResult(result)) => Some(result.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results, ["initial answer"]);
        h.shutdown().expect("shutdown");
        return;
    }

    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .contains_key(&side_cid),
        "side conversation must stay alive to process queued agent.message_received"
    );
    assert!(
        delegate_events
            .lock()
            .expect("delegate events")
            .iter()
            .all(|routed| {
                !matches!(
                    peel_inner_event(&routed.frame),
                    Some(Event::StartAgentResult(_))
                )
            }),
        "start result must wait until the message turn completes"
    );
    let message_spid = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(spid, prompt_cid)| {
            (prompt_cid == &side_cid && spid != &side_spid).then_some(spid.clone())
        })
        .expect("message prompt dispatched");
    let prompt = read_prompt_created(&h, &message_spid);
    let serialized = serde_json::to_string(&prompt.context.flatten()).expect("json");
    assert!(serialized.contains("please include this"));

    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: message_spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::Assistant,
            content: vec![ContentPart::Text {
                text: "final answer".to_owned(),
            }],
            phase: None,
            responses_raw_json: None,
        })],
        stop_reason: tau_proto::ProviderStopReason::EndTurn,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        usage: None,
        originator: tau_proto::PromptOriginator::Extension {
            name: crate::test_extension_name("conn-delegate"),
            query_id: "q-message".to_owned(),
        },
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("side message response");

    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .contains_key(&side_cid),
        "tool-backed side conversation stays targetable after message turn"
    );
    let events = delegate_events.lock().expect("delegate events");
    let result = events
        .iter()
        .find_map(|routed| match peel_inner_event(&routed.frame) {
            Some(Event::StartAgentResult(result)) if result.query_id == "q-message" => Some(result),
            _ => None,
        })
        .expect("query result routed");
    assert_eq!(result.text, "final answer");
    h.shutdown().expect("shutdown");
}

/// An eager outer-turn-finished policy must defer its decision when a side
/// agent's terminal will continue for a pending message wake. This prevents the
/// first terminal from stranding decision ownership before the final terminal,
/// and proves the accepted suffix remains identical under replay and restart.
#[test]
fn side_agent_pending_message_wake_defers_automatic_decision_until_final_response() {
    check_parked_delegate_terminal(false);
}

#[test]
fn side_agent_committed_automatic_decision_wins_over_late_deadline() {
    check_parked_delegate_terminal(true);
}

fn check_parked_delegate_terminal(delayed: bool) {
    use crate::agent::DeliveryDeadlineKind;

    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let durable_agent_id;
    {
        let mut h = quiet_provider_harness(&state).expect("start");
        h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .supports_standalone_compaction = true;
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("selected role")
            .compactions
            .insert(
                "side-message-final-terminal".to_owned(),
                tau_config::settings::CompactionPolicy {
                    threshold: path_tau_config_settings::CompactionPolicyThreshold::Tokens(1),
                    enable: true,
                    when: tau_config::settings::ContextPolicyWhen {
                        idle: None,
                        at: path_tau_config_settings::ContextPolicyPoint::OuterTurnFinished,
                        statuses: Some(vec![tau_proto::AgentWorkStatusPhase::Working]),
                    },
                },
            );
        let delegate_events = connect_test_tool(&mut h, "conn-delegate");
        let parent = ensure_test_user_agent(&mut h);
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert("delegate-call".into(), parent);
        h.handle_start_agent_request(
            &crate::test_connection_id("conn-delegate"),
            StartAgentRequest {
                trusted_internal_spans: Vec::new(),
                parent_agent: None,
                query_id: "q-policy-message".to_owned(),
                instruction: "side task".to_owned(),
                role: Some(h.config.selected_role.clone()),
                input_stats: tau_proto::ToolUseStats::default(),
                tool_call_id: Some("delegate-call".into()),
                task_name: None,
            },
        )
        .expect("query");

        let (first_prompt_id, side_cid) = h
            .prompt_coordination
            .prompt_runtime
            .agents
            .iter()
            .find_map(|(prompt_id, prompt_cid)| {
                (prompt_cid.as_str() != "default").then(|| (prompt_id.clone(), prompt_cid.clone()))
            })
            .expect("side prompt");
        durable_agent_id = h.agent_runtime.agent_registry.agents[&side_cid]
            .identity
            .agent_id
            .clone()
            .expect("durable side agent");
        h.publish_event(
            Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
            Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                delivery_delay: delayed.then_some(Duration::from_secs(3600)),
                peer_address: None,
                intended_recipient: None,
                route_request: None,
                peer_review: None,
                message_id: tau_proto::AgentMessageId::parse("test-policy-message")
                    .expect("message id"),
                sender_id: crate::parse_agent_id("manager"),
                sender_session_id: None,
                cli_origin: None,
                recipient_id: crate::parse_agent_id(&durable_agent_id),
                kind: tau_proto::AgentMessageKind::Message,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: "include this before finishing".to_owned().into(),
            }),
        );

        let first_prompt = read_prompt_created(&h, &first_prompt_id);
        // The pending-message wake still owns this terminal, but must preserve
        // the explicit Working report after the agent settled this turn.
        for phase in [
            tau_proto::AgentWorkStatusPhase::Done,
            tau_proto::AgentWorkStatusPhase::Working,
        ] {
            h.report_agent_work_status(
                &side_cid,
                crate::WorkStatusReport::new(phase, "Finishing".into()).expect("valid report"),
            )
            .expect("accept status report");
        }
        let mut first_response = provider_text_response(
            &first_prompt.agent_prompt_id,
            first_prompt.agent_id,
            "initial answer",
        );
        first_response.originator = tau_proto::PromptOriginator::Extension {
            name: crate::test_extension_name("conn-delegate"),
            query_id: "q-policy-message".to_owned(),
        };
        first_response.usage = Some(tau_proto::ProviderTokenUsage {
            model: Some("test/model".into()),
            prompt_sent_tokens: 250,
            response_received_tokens: 1,
            ..Default::default()
        });
        reject_next_semantic_admission(&h);
        h.handle_provider_response_finished(first_response)
            .expect("first terminal");
        assert!(
            event_log_events(&h).iter().all(|event| !matches!(
                event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == first_prompt_id
            )),
            "a rejected first terminal must not appear canonical"
        );
        let retained = h
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .get(&side_cid)
            .expect("terminal continuation remains retryable");
        let RetainedAgentPublish {
            publication: Some(publication),
            completion:
                AgentPublishCompletion::GatedFinal {
                    disposition: GatedFinalDisposition::Accept { terminal },
                    ..
                },
        } = retained
        else {
            panic!("pending-message terminal must retain its exact gated acceptance");
        };
        assert_eq!(terminal.response.agent_prompt_id, first_prompt_id);
        if delayed {
            // Advance just this receipt past its finite deadline while
            // admission owns an already prepared automatic decision.
            let decision = terminal
                .response
                .automatic_compaction_decision
                .clone()
                .expect("first answer owns decision");
            let agent = h
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(&side_cid)
                .expect("delegate");
            let schedule = agent.dispatch.pending_message_wakes[0]
                .delivery_schedule
                .as_mut()
                .expect("finite delay");
            schedule.mark_ready_at(
                DeliveryDeadlineKind::Idle,
                Instant::now() + Duration::from_secs(3601),
            );
            h.retry_pending_agent_publications();
            assert!(delegate_events.lock().expect("delegate events").iter().any(|routed|
                matches!(peel_inner_event(&routed.frame), Some(Event::StartAgentResult(result))
                    if result.text == "initial answer")));
            let events = event_log_events(&h);
            assert_eq!(events.iter().filter(|event| matches!(event,
                Event::AgentOuterTurnFinished(finished) if finished.automatic_compaction_decision.as_ref()
                    == Some(&decision.transaction_id))).count(), 1);
            assert_eq!(events.iter().filter(|event| matches!(event,
                Event::AgentStandaloneCompactionStarted(started)
                    if matches!(&started.trigger, tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { decision_id }
                        if decision_id == &decision.transaction_id))).count(), 1);
            assert_eq!(
                h.agent_runtime.agent_registry.agents[&side_cid]
                    .dispatch
                    .pending_message_wakes
                    .len(),
                1
            );
            h.shutdown().expect("shutdown");
            return;
        }
        assert!(terminal.response.automatic_compaction_decision.is_none());
        assert!(matches!(
            publication.approved_event.as_ref(),
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == first_prompt_id
                    && response.automatic_compaction_decision.is_none()
        ));
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .agents
                .iter()
                .all(|(prompt_id, prompt_cid)| {
                    prompt_cid != &side_cid || prompt_id == &first_prompt_id
                }),
            "the message-wake successor cannot dispatch before T1 commits"
        );
        h.retry_pending_agent_publications();

        assert_eq!(
            h.agent_runtime.agent_registry.agents[&side_cid]
                .turn
                .work_status
                .phase(),
            tau_proto::AgentWorkStatusPhase::Working
        );
        let after_first = event_log_events(&h);
        let first_terminal = after_first
            .iter()
            .find_map(|event| match event {
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == first_prompt_id =>
                {
                    Some(response)
                }
                _ => None,
            })
            .expect("canonical first terminal");
        assert!(
            first_terminal.automatic_compaction_decision.is_none(),
            "a terminal that continues for a message wake cannot own the final decision"
        );
        assert!(after_first.iter().all(|event| !matches!(
            event,
            Event::AgentOuterTurnFinished(_) | Event::AgentStandaloneCompactionStarted(_)
        )));
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty(),
            "successful retry must clear the retained first-terminal completion"
        );
        let outer_turn_id = after_first
            .iter()
            .find_map(|event| match event {
                Event::AgentOuterTurnStarted(started)
                    if started.agent_prompt_id == first_prompt_id =>
                {
                    Some(started.outer_turn_id.clone())
                }
                _ => None,
            })
            .expect("outer turn");
        let successor_prompt_id = h
            .prompt_coordination
            .prompt_runtime
            .agents
            .iter()
            .find_map(|(prompt_id, prompt_cid)| {
                (prompt_cid == &side_cid && prompt_id != &first_prompt_id)
                    .then(|| prompt_id.clone())
            })
            .expect("message-wake successor");
        assert!(after_first.iter().any(|event| matches!(
            event,
            Event::AgentPromptStarted(started)
                if started.agent_prompt_id == successor_prompt_id
                    && started.outer_turn_id.as_ref() == Some(&outer_turn_id)
        )));

        let successor_prompt = read_prompt_created(&h, &successor_prompt_id);
        let mut final_response = provider_text_response(
            &successor_prompt.agent_prompt_id,
            successor_prompt.agent_id,
            "final answer",
        );
        final_response.originator = tau_proto::PromptOriginator::Extension {
            name: crate::test_extension_name("conn-delegate"),
            query_id: "q-policy-message".to_owned(),
        };
        final_response.usage = Some(tau_proto::ProviderTokenUsage {
            model: Some("test/model".into()),
            prompt_sent_tokens: 250,
            response_received_tokens: 1,
            ..Default::default()
        });
        h.handle_provider_response_finished(final_response)
            .expect("final terminal");

        let events = event_log_events(&h);
        let decisions = events
            .iter()
            .filter_map(|event| match event {
                Event::ProviderResponseFinished(response) => {
                    response.automatic_compaction_decision.as_ref()
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(decisions.len(), 1);
        let decision = decisions[0];
        assert_eq!(decision.outer_turn_id, outer_turn_id);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    Event::AgentOuterTurnFinished(finished)
                        if finished.outer_turn_id == outer_turn_id
                            && finished.automatic_compaction_decision.as_ref()
                                == Some(&decision.transaction_id)
                ))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    Event::AgentStandaloneCompactionStarted(started)
                        if matches!(
                            &started.trigger,
                            tau_proto::StandaloneCompactionTrigger::AutomaticPolicy {
                                decision_id
                            } if decision_id == &decision.transaction_id
                        )
                ))
                .count(),
            1
        );
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty(),
            "the final terminal and protected suffix must commit without retained retry"
        );

        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(&durable_agent_id)
            .expect("durable records");
        let live = h
            .session_runtime
            .agent_store
            .agent(&durable_agent_id)
            .expect("live tree");
        let cold = tau_core::AgentTree::try_from_events(
            crate::parse_agent_id(&durable_agent_id),
            &records,
        )
        .expect("cold replay");
        assert_eq!(live, &cold, "live append and cold replay must agree");
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");

    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let records = resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(&durable_agent_id)
        .expect("resumed durable records");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
            .count(),
        1,
        "restart must not duplicate the outer-turn finish"
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentStandaloneCompactionStarted(_)))
            .count(),
        1,
        "restart must not duplicate the protected automatic start"
    );
    assert!(
        resumed
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty(),
        "restart must not reconstruct a rejected retained completion"
    );
    resumed.shutdown().expect("shutdown resumed harness");
}

#[test]
fn agent_prompt_created_uses_refs_for_linear_extension() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    append_user_message_via_event(&mut h, "s1", "hello");
    let spid1 = h.send_prompt_to_agent("s1");
    let prompt1 = read_prompt_created(&h, &spid1);

    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid1.clone(),
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::Assistant,

            content: vec![ContentPart::Text {
                text: "hi".to_owned(),
            }],

            phase: None,
            responses_raw_json: None,
        })],

        stop_reason: tau_proto::ProviderStopReason::EndTurn,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("finish first");

    append_user_message_via_event(&mut h, "s1", "again");
    let spid2 = h.send_prompt_to_agent("s1");
    let raw2 = read_raw_prompt_created(&h, &spid2);
    let prompt2 = read_prompt_created(&h, &spid2);
    assert!(raw2.tools_ref.is_none());
    assert_eq!(raw2.system_prompt, prompt1.system_prompt);
    assert_eq!(prompt2.system_prompt, prompt1.system_prompt);
    assert_eq!(raw2.context.flatten(), prompt2.context.flatten());
    assert_eq!(prompt2.tools, prompt1.tools);

    h.shutdown().expect("shutdown");
}

/// Internal extension prompt submissions must stay hidden while still producing
/// harness-owned prompt facts for timer and other wakeup extensions.
#[test]
fn extension_internal_prompt_submit_request_routes_as_internal_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "utils-ext",
        "utils-ext",
        tau_proto::ClientKind::Tool,
    );
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);

    h.handle_extension_event(
        "utils-ext",
        TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
            tau_proto::ExtInternalPromptSubmitRequest {
                delivery_delay: Some(Duration::ZERO),
                agent_id: agent_id.clone(),
                content: tau_proto::InternalPromptContent::Notice(
                    tau_proto::ContextNotice::builder("timer fired"),
                ),
                ctx_id: Some("timer:wake:1".to_owned()),
                activation_kind: None,
            },
        )),
    )
    .expect("submit internal prompt request");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSubmitted(prompt)
            if prompt.agent_id == agent_id
                && prompt.text == tau_proto::InternalPromptContent::Notice(tau_proto::ContextNotice::builder("timer fired")).render()
                && prompt.trusted_internal_spans[0].authority == tau_proto::ContextAuthority::System
                && prompt.message_class == tau_proto::PromptMessageClass::Internal
                && prompt.submission_source
                    == tau_proto::PromptSubmissionSource::Extension {
                        timer_fired: false,
                        name: tau_proto::ExtensionName::parse("utils-ext")
                            .expect("configured extension name"),
                    }
                && prompt.ctx_id.as_deref() == Some("timer:wake:1")
    )));

    h.shutdown().expect("shutdown");
}

/// Extension semantics survive queueing, canonical publication and cold replay
/// without changing model bytes or treating literal notice markup as authority.
#[test]
fn extension_internal_content_survives_publication_and_replay() {
    let body = "  Timer `literal` fired: <notice>literal</notice> &lt;notice&gt;\nnext line  ";
    for content in [
        tau_proto::InternalPromptContent::Notice(
            tau_proto::ContextNotice::builder(body)
                .custom_attribute("detail", "producer metadata")
                .expect("attribute"),
        ),
        tau_proto::InternalPromptContent::Data(tau_proto::ContextMessage::builder(body)),
    ] {
        for steered in [false, true] {
            let td = TempDir::new().expect("tempdir");
            let mut h = echo_harness(td.path()).expect("harness");
            connect_ready_configured_extension(
                &mut h,
                "utils-ext",
                "utils-ext",
                tau_proto::ClientKind::Tool,
            );
            h.config.selected_model = Some("test/model".into());
            let cid = ensure_test_user_agent(&mut h);
            let agent_id = durable_agent_id_for_conversation(&h, &cid);
            if steered {
                h.set_agent_turn_state(
                    &cid,
                    AgentTurnState::AgentThinking {
                        agent_prompt_id: test_agent_prompt_id("busy-prompt"),
                    },
                );
            }
            h.handle_extension_event(
                "utils-ext",
                TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
                    tau_proto::ExtInternalPromptSubmitRequest {
                        delivery_delay: Some(Duration::ZERO),
                        agent_id: agent_id.clone(),
                        content: content.clone(),
                        ctx_id: Some("timer:literal:3".to_owned()),
                        activation_kind: Some(tau_proto::InternalPromptActivationKind::Timer),
                    },
                )),
            )
            .expect("submit semantic content");
            if steered {
                h.fold_pending_prompts_as_steered(&cid);
            }
            let event = event_log_events(&h)
                .into_iter()
                .find(|event| match event {
                    Event::AgentPromptSubmitted(prompt) => prompt.internal_content.is_some(),
                    Event::AgentPromptSteered(prompt) => prompt.internal_content.is_some(),
                    _ => false,
                })
                .expect("canonical prompt");
            let (text, spans, retained, source, ctx_id) = match &event {
                Event::AgentPromptSubmitted(prompt) => {
                    assert!(!steered);
                    (
                        &prompt.text,
                        &prompt.trusted_internal_spans,
                        &prompt.internal_content,
                        &prompt.submission_source,
                        &prompt.ctx_id,
                    )
                }
                Event::AgentPromptSteered(prompt) => {
                    assert!(steered);
                    (
                        &prompt.text,
                        &prompt.trusted_internal_spans,
                        &prompt.internal_content,
                        &prompt.submission_source,
                        &prompt.ctx_id,
                    )
                }
                _ => unreachable!("selected prompt"),
            };
            assert_eq!(text, &content.render());
            assert_eq!(retained.as_ref(), Some(&content));
            assert_eq!(
                retained
                    .as_ref()
                    .expect("retained content")
                    .ui_body()
                    .as_str(),
                body
            );
            assert_eq!(ctx_id.as_deref(), Some("timer:literal:3"));
            assert_eq!(
                source,
                &tau_proto::PromptSubmissionSource::Extension {
                    timer_fired: true,
                    name: crate::test_extension_name("utils-ext"),
                }
            );
            assert_eq!(
                spans,
                &[tau_proto::TrustedInternalSpan {
                    authority: content.authority(),
                    envelope: Some(tau_proto::SemanticEnvelope::ExtensionOutput),
                    start: 0,
                    end: u32::try_from(text.len()).expect("small test body"),
                }]
            );
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(agent_id.as_str())
                .expect("durable records");
            let cold = tau_core::AgentTree::try_from_events(agent_id.clone(), &records)
                .expect("cold replay");
            assert_eq!(
                h.session_runtime
                    .agent_store
                    .agent(agent_id.as_str())
                    .expect("live agent tree"),
                &cold
            );
            // Exercise the encoded fact consumed by late UI subscribers too.
            let encoded = serde_json::to_vec(&event).expect("encode");
            let decoded: Event = serde_json::from_slice(&encoded).expect("decode");
            assert_eq!(decoded, event);
            h.shutdown().expect("shutdown");
        }
    }
}

/// An unrelated create must preserve a parented extension worker's active
/// inference and the internal wake queued behind it.
#[test]
fn ui_create_preserves_parented_worker_and_queued_internal_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "utils-ext",
        "utils-ext",
        tau_proto::ClientKind::Tool,
    );
    h.config.selected_model = Some("test/model".into());
    let parent = ensure_test_user_agent(&mut h);
    let mut query = ext_query("parented");
    query.parent_agent = Some(durable_agent_id_for_conversation(&h, &parent));
    h.handle_start_agent_request(&crate::test_connection_id("utils-ext"), query)
        .expect("start parented worker");
    let cid = ext_query_cid(&h, "parented").expect("worker");
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let prompt = read_nth_prompt_created(&h, 0);

    h.handle_extension_event(
        "utils-ext",
        TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
            tau_proto::ExtInternalPromptSubmitRequest {
                delivery_delay: Some(Duration::ZERO),
                agent_id: agent_id.clone(),
                content: tau_proto::InternalPromptContent::Notice(
                    tau_proto::ContextNotice::builder("queued internal wake"),
                ),
                ctx_id: Some("internal-before-create".to_owned()),
                activation_kind: None,
            },
        )),
    )
    .expect("queue configured extension internal prompt");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .len(),
        1
    );

    create_unrelated_agent(&mut h, "during-parented");
    let dispatch = &h.agent_runtime.agent_registry.agents[&cid].dispatch;
    assert_eq!(
        dispatch.in_flight_prompt.as_ref(),
        Some(&prompt.agent_prompt_id)
    );
    assert_eq!(dispatch.pending_prompts.len(), 1);
    assert_eq!(
        dispatch.pending_prompts[0].ctx_id.as_deref(),
        Some("internal-before-create")
    );

    h.shutdown().expect("shutdown");
}

/// Bad extension prompt targets must be rejected with user-visible harness
/// notice and must not create durable prompt facts for arbitrary agent ids.
#[test]
fn extension_internal_prompt_submit_request_rejects_unknown_agent() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "utils-ext",
        "utils-ext",
        tau_proto::ClientKind::Tool,
    );

    h.handle_extension_event(
        "utils-ext",
        TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
            tau_proto::ExtInternalPromptSubmitRequest {
                delivery_delay: Some(Duration::ZERO),
                agent_id: tau_proto::AgentId::parse("missing-agent").expect("agent id"),
                content: tau_proto::InternalPromptContent::Data("hello".into()),
                ctx_id: None,
                activation_kind: None,
            },
        )),
    )
    .expect("reject prompt request");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::HarnessNotice(info) if info.message.contains("unknown or unloaded agent")
    )));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSubmitted(prompt) if prompt.text == "hello"
    )));

    h.shutdown().expect("shutdown");
}

/// Queued extension internal-prompt requests preserve their ctx_id when they
/// are folded as steering messages, giving timer restore replayable fired
/// evidence.
#[test]
fn queued_extension_internal_prompt_submit_request_preserves_ctx_id_when_steered() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "utils-ext",
        "utils-ext",
        tau_proto::ClientKind::Tool,
    );
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.set_agent_turn_state(
        &cid,
        AgentTurnState::AgentThinking {
            agent_prompt_id: test_agent_prompt_id("busy-prompt"),
        },
    );
    h.handle_extension_event(
        "utils-ext",
        TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
            tau_proto::ExtInternalPromptSubmitRequest {
                delivery_delay: Some(Duration::ZERO),
                agent_id: agent_id.clone(),
                content: tau_proto::InternalPromptContent::Notice(
                    tau_proto::ContextNotice::builder("timer fired"),
                ),
                ctx_id: Some("timer:wake:1".to_owned()),
                activation_kind: None,
            },
        )),
    )
    .expect("queue internal prompt request");
    h.fold_pending_prompts_as_steered(&cid);

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSteered(steered)
            if steered.agent_id == agent_id
                && steered.text == tau_proto::InternalPromptContent::Notice(tau_proto::ContextNotice::builder("timer fired")).render()
                && steered.trusted_internal_spans[0].authority == tau_proto::ContextAuthority::System
                && steered.message_class == tau_proto::PromptMessageClass::Internal
                && steered.submission_source
                    == tau_proto::PromptSubmissionSource::Extension {
                        timer_fired: false,
                        name: tau_proto::ExtensionName::parse("utils-ext")
                            .expect("configured extension name"),
                    }
                && steered.ctx_id.as_deref() == Some("timer:wake:1")
    )));

    h.shutdown().expect("shutdown");
}

/// Queued extension internal-prompt requests must keep their own ctx_id values;
/// coalescing into one inference must not overwrite their canonical
/// correlations.
#[test]
fn queued_extension_internal_prompt_submit_requests_preserve_individual_ctx_ids() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "utils-ext",
        "utils-ext",
        tau_proto::ClientKind::Tool,
    );
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.set_agent_turn_state(
        &cid,
        AgentTurnState::AgentThinking {
            agent_prompt_id: test_agent_prompt_id("busy-prompt"),
        },
    );

    for (text, ctx_id) in [("first", "ctx-1"), ("second", "ctx-2")] {
        h.handle_extension_event(
            "utils-ext",
            TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
                tau_proto::ExtInternalPromptSubmitRequest {
                    delivery_delay: Some(Duration::ZERO),
                    agent_id: agent_id.clone(),
                    content: tau_proto::InternalPromptContent::Data(text.into()),
                    ctx_id: Some(ctx_id.to_owned()),
                    activation_kind: None,
                },
            )),
        )
        .expect("queue prompt request");
    }

    let queued_ctx_ids: Vec<_> = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts
        .iter()
        .map(|prompt| prompt.ctx_id.as_deref())
        .collect();
    assert_eq!(queued_ctx_ids, vec![Some("ctx-1"), Some("ctx-2")]);

    h.set_agent_turn_state(&cid, AgentTurnState::Idle);
    h.try_advance_queue();
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptCreated(created)
            if created.agent_id == agent_id && created.ctx_id.as_deref() == Some("ctx-1")
    )));

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSteered(prompt)
            if prompt.agent_id == agent_id && prompt.ctx_id.as_deref() == Some("ctx-2")
    )));
    let prompt = serde_json::to_string(&read_nth_prompt_created(&h, 0)).expect("prompt");
    assert!(prompt.contains("first") && prompt.contains("second"));
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );

    h.shutdown().expect("shutdown");
}

/// Ensures the exact-text editor retains `replace` only for ext-shell routing
/// and reports, while the provider-visible request and terminal facts use
/// `edit` for both successful and failed calls.
#[test]
fn exact_text_edit_alias_preserves_canonical_and_extension_lifecycle_names() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let file = td.path().join("exact-text.txt");
    std::fs::write(&file, "before\n").expect("seed exact-text file");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);

    let exact_text_arguments = |old_text: &str| {
        CborValue::Map(vec![
            (
                CborValue::Text("path".to_owned()),
                CborValue::Text(file.display().to_string()),
            ),
            (
                CborValue::Text("edits".to_owned()),
                CborValue::Array(vec![CborValue::Map(vec![
                    (
                        CborValue::Text("oldText".to_owned()),
                        CborValue::Text(old_text.to_owned()),
                    ),
                    (
                        CborValue::Text("newText".to_owned()),
                        CborValue::Text("after\n".to_owned()),
                    ),
                ])]),
            ),
        ])
    };
    let dispatch_response =
        |h: &mut Harness, prompt_id: AgentPromptId, call_id: &str, arguments: CborValue| {
            h.handle_provider_response_finished(accepted_user_tool_calls(
                prompt_id,
                tau_proto::AgentId::parse("main").expect("agent id"),
                vec![ContextItem::ToolCall(ToolCallItem {
                    call_id: call_id.into(),
                    name: ToolName::new("edit"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments,
                    raw_arguments_json: None,
                    responses_envelope: None,
                })],
            ))
            .expect("dispatch visible edit");
        };

    let success_prompt = test_agent_prompt_id("exact-text-success-prompt");
    seed_agent_thinking(&mut h, &cid, success_prompt.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(success_prompt.clone(), cid.clone());
    dispatch_response(
        &mut h,
        success_prompt,
        "exact-text-success",
        tau_proto::json_to_cbor(&serde_json::json!({
            "path":file, "edits":r#"{"oldText":"before\n","newText":"after\n"}"#
        })),
    );
    let successful_report = drive_harness_until_extension_tool_report(&mut h, "exact-text-success");
    drive_harness_until_tool_turn_empty(&mut h);
    assert_eq!(
        std::fs::read_to_string(&file).expect("read changed file"),
        "after\n"
    );
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolRequest(request)
            if request.call_id.as_str() == "exact-text-success"
                && request.tool_name.as_str() == "edit"
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolStarted(started)
            if started.call_id.as_str() == "exact-text-success"
                && started.tool_name.as_str() == "replace"
    )));
    assert!(matches!(
        successful_report,
        Event::ToolResultReported(result)
            if result.tool_name.as_str() == "replace"
    ));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ProviderToolResult(result)
            if result.call_id.as_str() == "exact-text-success"
                && result.tool_name.as_str() == "edit"
    )));

    h.shutdown().expect("shutdown successful-call harness");

    let mut h = echo_harness(td.path().join("error-state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let cid = ensure_test_user_agent(&mut h);
    let error_prompt = test_agent_prompt_id("exact-text-error-prompt");
    seed_agent_thinking(&mut h, &cid, error_prompt.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(error_prompt.clone(), cid.clone());
    dispatch_response(
        &mut h,
        error_prompt,
        "exact-text-error",
        exact_text_arguments("missing"),
    );
    let error_report = drive_harness_until_extension_tool_report(&mut h, "exact-text-error");
    drive_harness_until_tool_turn_empty(&mut h);
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolRequest(request)
            if request.call_id.as_str() == "exact-text-error"
                && request.tool_name.as_str() == "edit"
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolStarted(started)
            if started.call_id.as_str() == "exact-text-error"
                && started.tool_name.as_str() == "replace"
    )));
    assert!(matches!(
        error_report,
        Event::ToolErrorReported(error)
            if error.tool_name.as_str() == "replace"
    ));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ProviderToolError(error)
            if error.call_id.as_str() == "exact-text-error"
                && error.tool_name.as_str() == "edit"
    )));

    h.shutdown().expect("shutdown");
}

/// Extensions must not forge harness-owned or otherwise non-extension-owned
/// facts through the generic fallback `emit` path.
#[test]
fn inbound_non_extension_owned_fallback_events_are_ignored() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    for forged in [
        Event::SessionStarted(tau_proto::SessionStarted {
            session_id: test_session_id("forged-session"),
            reason: tau_proto::SessionStartReason::Initial,
        }),
        Event::SessionShutdown(tau_proto::SessionShutdown {
            session_id: test_session_id("forged-session"),
        }),
        Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
            main: false,
            agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                .expect("test identifier must be valid"),

            session_id: test_session_id("forged-session"),
            agent_id: crate::parse_agent_id("forged-agent"),
            ephemeral: false,
        }),
        Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
            session_id: test_session_id("forged-session"),
            agent_id: crate::parse_agent_id("forged-agent"),
        }),
        Event::AgentRuntimeUnavailable(tau_proto::AgentRuntimeUnavailable {
            session_id: test_session_id("forged-session"),
            agent_id: crate::parse_agent_id("forged-agent"),
        }),
        Event::AgentStarted(tau_proto::AgentStarted {
            creator: Some(tau_proto::AgentCreator::default()),

            parent_agent: None,
            agent_id: crate::parse_agent_id("forged-agent"),
            role: "engineer".to_owned(),
            display_name: None,
            metadata: Vec::new(),
            ephemeral: false,
        }),
        Event::StartAgentAccepted(tau_proto::StartAgentAccepted {
            start_id: tau_proto::StartOperationId(1),
            query_id: "delegate-0".to_owned(),
            agent_id: crate::parse_agent_id("forged-agent"),
        }),
        Event::StartAgentResult(tau_proto::StartAgentResult {
            query_id: "delegate-0".to_owned(),
            text: "forged result".to_owned(),
            error: None,
        }),
        Event::ProviderCacheMissDiagnostic(tau_proto::ProviderCacheMissDiagnostic {
            agent_prompt_id: test_agent_prompt_id("forged-prompt"),
            model: "provider/model".into(),
            originator: tau_proto::PromptOriginator::User,
            tool_choice: tau_proto::ToolChoice::default(),
            ws_pool_delta: None,
            input_tokens: 1,
            cached_tokens: 0,
            previous_input_tokens: 1,
            cacheable_input_tokens: 1,
            corrected_cache_efficiency: 0.0,
        }),
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id: crate::parse_agent_id("forged-agent"),
            text: "forged submitted".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            display_name: None,
            ctx_id: None,
        }),
        Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
            discovery_context: None,
            inference_activation: false,
            agent_id: crate::parse_agent_id("forged-agent"),
            text: "forged injected".to_owned(),
            message_class: tau_proto::PromptMessageClass::Internal,
        }),
        Event::AgentPromptSteered(tau_proto::AgentPromptSteered {
            internal_content: None,
            delayed: false,
            self_compaction_terminal: None,
            inference_activation: true,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            agent_id: crate::parse_agent_id("forged-agent"),
            text: "forged steered".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            ctx_id: None,
        }),
    ] {
        let baseline_seq = h.runtime_io.event_log.next_seq();
        h.handle_extension_message(
            &crate::test_connection_id("extension"),
            TestMessage::Emit(tau_proto::Emit {
                event: Box::new(forged.clone()),
                persist: true,
            }),
        )
        .expect("extension emit");
        assert!(
            h.runtime_io.event_log.get_next_from(baseline_seq).is_none(),
            "forged {} must not be published",
            forged.name()
        );
    }

    assert!(h.session_runtime.store.session("forged-session").is_none());
    assert!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test("forged-agent")
            .expect("agent events")
            .is_empty()
    );

    h.shutdown().expect("shutdown");
}

/// A restored extension request without a reconstructible requester route must
/// remain inspectable but reject watch and message admission before provider
/// work.
#[test]
fn cold_restore_classifies_unroutable_extension_worker_as_unavailable() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let (worker_agent_id, parent_agent_id) = {
        let mut h = echo_harness(&sp).expect("start");
        h.config.selected_model = Some("test/model".into());
        let _extension = connect_test_tool(&mut h, "external-delegate");
        let parent_cid = ensure_test_user_agent(&mut h);
        let parent_agent_id = durable_agent_id_for_conversation(&h, &parent_cid);
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert("external-call".into(), parent_cid);
        let mut query = ext_query("external-query");
        query.tool_call_id = Some("external-call".into());
        h.handle_start_agent_request(&crate::test_connection_id("external-delegate"), query)
            .expect("start extension worker");
        let worker_cid = ext_query_cid(&h, "external-query").expect("worker");
        let worker_agent_id = durable_agent_id_for_conversation(&h, &worker_cid);
        h.handle_authenticated_ui_prompt_submitted(
            crate::harness::harness_connection_id(),
            UiPromptSubmitted {
                response_schema: None,
                delivery_delay: None,
                literal: false,
                session_id: test_session_id("s1"),
                text: "keep coordinating".to_owned(),
                agent_id: parent_agent_id.clone(),
                message_class: tau_proto::PromptMessageClass::User,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: None,
            },
        )
        .expect("leave coordinator interrupted");
        h.shutdown().expect("shutdown interrupted worker");
        (worker_agent_id, parent_agent_id)
    };

    let mut resumed =
        echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert!(
        !resumed
            .agent_runtime
            .agent_registry
            .agent_routes
            .contains_key(worker_agent_id.as_str())
    );
    assert!(
        resumed
            .agent_runtime
            .agent_registry
            .restored_unavailable
            .contains_key(worker_agent_id.as_str())
    );
    assert_eq!(
        resumed.agent_message_recipient_status(worker_agent_id.as_str()),
        crate::harness::AgentMessageRecipientStatus::RestoredUnavailable
    );
    assert_eq!(
        resumed
            .bootstrap_agent_for_id("fresh")
            .expect("unavailable worker retains inspectable markers"),
        None
    );
    let watch_error = resumed
        .try_set_agent_watch(
            parent_agent_id.as_str(),
            worker_agent_id.as_str(),
            true,
            tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        )
        .expect_err("unavailable target must reject watch");
    assert!(watch_error.contains("cannot resume its pre-restart delegation"));
    let parent_cid = resumed
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(parent_agent_id.as_str())
        .cloned()
        .expect("parent route");
    let message_error = resumed
        .publish_agent_message_from_agent(
            &parent_cid,
            worker_agent_id.to_string(),
            "must not run".to_owned().into(),
        )
        .expect_err("unavailable target must reject message");
    assert!(message_error.contains("cannot resume its pre-restart delegation"));
    assert!(
        resumed
            .prompt_coordination
            .prompt_runtime
            .agents
            .values()
            .all(|cid| cid != &crate::parse_agent_id(worker_agent_id.as_str()))
    );
    let summaries =
        path_crate_internal_tools::InternalToolHost::new(&mut resumed).current_agent_summaries();
    assert!(summaries.iter().any(|summary| {
        summary.agent_id == worker_agent_id.as_str()
            && summary.state == path_crate_internal_tools::InternalAgentState::RestoredUnavailable
    }));
    let live_parent = summaries
        .iter()
        .find(|summary| summary.agent_id == parent_agent_id.as_str())
        .expect("live parent summary");
    let parent_role = live_parent.role.clone();
    let parent_group = live_parent.group.clone();
    resumed
        .agent_runtime
        .agent_registry
        .stopped_ids
        .insert(parent_agent_id.clone());
    let represented_summaries =
        path_crate_internal_tools::InternalToolHost::new(&mut resumed).current_agent_summaries();
    assert_eq!(
        represented_summaries
            .iter()
            .filter(|summary| summary.agent_id == parent_agent_id.as_str())
            .count(),
        1,
        "a represented live id must suppress its stopped projection"
    );
    resumed.remove_agent(&parent_cid);
    resumed.config.selected_role = "fallback-role".to_owned();
    let summaries =
        path_crate_internal_tools::InternalToolHost::new(&mut resumed).current_agent_summaries();
    let stopped_parent = summaries
        .iter()
        .find(|summary| summary.agent_id == parent_agent_id.as_str())
        .expect("stopped parent summary");
    assert_eq!(
        stopped_parent.state,
        path_crate_internal_tools::InternalAgentState::Stopped
    );
    assert_eq!(stopped_parent.role, parent_role);
    assert_eq!(stopped_parent.group, parent_group);
    assert!(
        summaries
            .windows(2)
            .all(|pair| pair[0].agent_id <= pair[1].agent_id),
        "agent summaries remain sorted by public id"
    );
    resumed.shutdown().expect("shutdown resumed harness");
}

/// Pre-accounting journals can lack `AgentStarted.creator`; an extension
/// originator alone must never count as a reconstructible completion route.
#[test]
fn cold_restore_classifies_legacy_extension_worker_without_creator_as_unavailable() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let agent_id = tau_proto::AgentId::parse("legacy-extension-worker").expect("agent id");
    let sessions_dir = tau_config::settings::sessions_dir_of(&sp);
    let mut session_store =
        tau_core::SessionStore::open_fixture(&sessions_dir).expect("session store");
    session_store
        .record_session_meta("s1")
        .expect("session metadata");
    session_store
        .append_session_event(
            "s1",
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse("legacy-init")
                    .expect("initialization id"),
                session_id: test_session_id("s1"),
                agent_id: agent_id.clone(),
                ephemeral: false,
            }),
        )
        .expect("membership");
    let mut agent_store = project_agent_fixture(&sp);
    for event in [
        Event::AgentStarted(tau_proto::AgentStarted {
            agent_id: agent_id.clone(),
            creator: None,
            parent_agent: None,
            role: "engineer".to_owned(),
            display_name: None,
            metadata: Vec::new(),
            ephemeral: false,
        }),
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id: agent_id.clone(),
            text: "unfinished legacy extension work".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::Extension {
                name: crate::test_extension_name("legacy-extension"),
                query_id: "legacy-query".to_owned(),
            },
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            display_name: None,
            ctx_id: None,
        }),
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id: agent_id.clone(),
            text: "later user navigation prompt".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    ] {
        agent_store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                tau_core::AgentEventParent::InheritHead,
                event,
                tau_proto::UnixMicros::now(),
            )
            .expect("legacy event");
    }
    drop(agent_store);
    drop(session_store);

    let mut h = echo_harness_with_start_reason("s1", &sp, tau_proto::SessionStartReason::Resume)
        .expect("resume");
    assert!(
        !h.agent_runtime
            .agent_registry
            .agent_routes
            .contains_key(agent_id.as_str())
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .restored_unavailable
            .contains_key(agent_id.as_str())
    );
    assert_eq!(
        h.agent_message_recipient_status(agent_id.as_str()),
        crate::harness::AgentMessageRecipientStatus::RestoredUnavailable
    );
    h.shutdown().expect("shutdown");
}

/// One captured turn is one occurrence even when an in-flight tool continuation
/// opens the first writable cut. A provider cannot consume the first part
/// alone.
#[test]
fn captured_turn_is_visible_together_at_idle_and_active_cuts() {
    for (active, attach, capable) in [
        (false, false, true),
        (true, false, true),
        (false, true, true),
        (true, true, true),
        (false, true, false),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        connect_ready_configured_extension(
            &mut h,
            "capture",
            "capture",
            tau_proto::ClientKind::Tool,
        );
        if capable {
            for model in h.provider_runtime.model_info.values_mut() {
                model
                    .tags
                    .push(tau_proto::ModelTag::new(tau_proto::AUDIO_RESULTS_TAG));
            }
        }
        let cid = ensure_test_user_agent(&mut h);
        let id = durable_agent_id_for_conversation(&h, &cid);
        if active {
            submit_authenticated_ui_prompt(
                &mut h,
                id.clone(),
                "prior work",
                tau_proto::PromptMessageClass::User,
            )
            .expect("prior work");
        }
        let part = |body, voice| {
            tau_proto::ContextMessage::builder(body)
                .custom_attribute("voice", voice)
                .expect("attribute")
        };
        let turn = tau_proto::CapturedTurn::new(
            "old-reader-only".into(),
            vec![part("first segment", "A"), part("second segment", "B")],
        )
        .expect("capture");
        let transcript = tau_proto::InternalPromptContent::CapturedTurn(turn);
        let audio = tau_proto::AudioReference {
            blob: tau_proto::BlobDescriptor::from_bytes(
                b"OggS...",
                tau_proto::BlobIdentity::anonymous(),
            )
            .expect("clip"),
        };
        let content = if attach {
            transcript
                .clone()
                .with_audio(audio.clone())
                .expect("recording")
        } else {
            transcript.clone()
        };
        h.handle_extension_event(
            "capture",
            TestProtocolItem::Event(Event::ExtInternalPromptSubmitRequest(
                tau_proto::ExtInternalPromptSubmitRequest {
                    agent_id: id.clone(),
                    ctx_id: Some("capture-id".into()),
                    activation_kind: None,
                    delivery_delay: Some(Duration::ZERO),
                    content: content.clone(),
                },
            )),
        )
        .expect("submit");
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1
        );
        if active {
            let first = read_nth_prompt_created(&h, 0);
            assert!(
                !serde_json::to_string(&first.context)
                    .expect("context")
                    .contains("segment")
            );
            h.handle_provider_response_finished(provider_tool_response(
                &first,
                "capture-tool",
                "unregistered_capture_tool",
                CborValue::Map(Vec::new()),
            ))
            .expect("continue");
        }
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1 + usize::from(active)
        );
        let prompt = read_nth_prompt_created(&h, usize::from(active));
        let media = prompt
            .context
            .flatten_iter()
            .flat_map(|item| item.provider_content().to_vec())
            .collect::<Vec<_>>();
        if attach && capable {
            assert_eq!(
                media,
                [tau_proto::ToolResultContentPart::AudioReference(audio)]
            );
        } else {
            assert!(media.is_empty());
        }
        let texts = prompt
            .context
            .flatten_iter()
            .filter_map(|item| match item {
                ContextItem::Message(message) => Some(message),
                _ => None,
            })
            .flat_map(|message| {
                message
                    .content
                    .into_iter()
                    .filter_map(move |part| match part {
                        ContentPart::Text { text } => Some((message.role.clone(), text)),
                        _ => None,
                    })
            })
            .collect::<Vec<_>>();
        assert!(
            !texts
                .iter()
                .any(|(_, text)| text.contains("old-reader-only"))
        );
        let captured = texts
            .iter()
            .filter(|(_, text)| text.contains("segment"))
            .collect::<Vec<_>>();
        let [(role, frame)] = captured.as_slice() else {
            panic!("expected one captured frame: {captured:?}")
        };
        assert_eq!(*role, tau_proto::ContextRole::ToolData);
        assert_eq!(
            without_context_time(frame),
            "<extension_output publisher=\"capture\">\n<message voice=\"A\">\nfirst segment\n</message>\n<message voice=\"B\">\nsecond segment\n</message>\n</extension_output>"
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(&id)
            .expect("records");
        assert_eq!(records.iter().filter(|r| matches!(&r.event, Event::AgentActivationQueued(q) if q.kind == tau_proto::ActivationKind::InternalPrompt)).count(), 1);
        let facts = records
            .iter()
            .filter_map(|r| match &r.event {
                Event::AgentPromptSubmitted(p) if p.ctx_id.as_deref() == Some("capture-id") => {
                    Some(&r.event)
                }
                Event::AgentPromptSteered(p) if p.ctx_id.as_deref() == Some("capture-id") => {
                    Some(&r.event)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let [fact] = facts.as_slice() else {
            panic!("expected a single capture fact")
        };
        for projected in [
            crate::harness::event_without_provider_image_bytes(fact),
            project_agent_replay_event((*fact).clone(), false),
        ] {
            let retained = match projected {
                Event::AgentPromptSubmitted(p) => p.internal_content,
                Event::AgentPromptSteered(p) => p.internal_content,
                _ => unreachable!(),
            };
            assert_eq!(retained.as_ref(), Some(&transcript));
        }
        let bytes = tau_proto::encode_message_to_vec(fact).expect("encode fact");
        let (source, spans, retained) =
            match tau_proto::decode_message_from_slice(&bytes).expect("replay fact") {
                Event::AgentPromptSubmitted(p) => (
                    p.submission_source,
                    p.trusted_internal_spans,
                    p.internal_content,
                ),
                Event::AgentPromptSteered(p) => (
                    p.submission_source,
                    p.trusted_internal_spans,
                    p.internal_content,
                ),
                _ => unreachable!("selected canonical prompt"),
            };
        assert_eq!(
            source,
            tau_proto::PromptSubmissionSource::Extension {
                name: crate::test_extension_name("capture"),
                timer_fired: false
            }
        );
        assert_eq!(
            spans,
            [tau_proto::TrustedInternalSpan {
                authority: tau_proto::ContextAuthority::ToolData,
                envelope: Some(tau_proto::SemanticEnvelope::ExtensionOutput),
                start: 0,
                end: u32::try_from(content.render().len()).expect("short capture")
            }]
        );
        assert_eq!(retained, Some(content));
        let cold = tau_core::AgentTree::try_from_events(id.clone(), &records).expect("cold replay");
        assert_eq!(
            &cold,
            h.session_runtime
                .agent_store
                .agent(id.as_str())
                .expect("live tree")
        );
        if attach && !capable {
            h.handle_provider_response_finished(provider_text_response(
                &prompt.agent_prompt_id,
                id.clone(),
                "text only",
            ))
            .expect("finish");
            for model in h.provider_runtime.model_info.values_mut() {
                model
                    .tags
                    .push(tau_proto::ModelTag::new(tau_proto::AUDIO_RESULTS_TAG));
            }
            submit_authenticated_ui_prompt(
                &mut h,
                id,
                "listen again",
                tau_proto::PromptMessageClass::User,
            )
            .expect("next turn");
            assert!(read_nth_prompt_created(&h, 1).context.has_audio());
        }
    }
}

/// Even a tagged model needs a provider that understands ToolData audio.
/// Prompt interceptors see the transcript but never the fetchable recording.
#[test]
fn data_prompt_audio_requires_a_compatible_provider_wire() {
    for (version, supported) in [
        (tau_proto::ProtocolVersion::new(29, 65), false),
        (tau_proto::PROTOCOL_VERSION, true),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        connect_ready_configured_extension(
            &mut h,
            "capture",
            "capture",
            tau_proto::ClientKind::Tool,
        );
        for model in h.provider_runtime.model_info.values_mut() {
            model
                .tags
                .push(tau_proto::ModelTag::new(tau_proto::AUDIO_RESULTS_TAG));
        }
        for connection in h.provider_runtime.model_routes.values() {
            h.runtime_io.bus.set_protocol_version(connection, version);
        }
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        let interceptor = connect_test_tool(&mut h, "prompt-observer");
        h.handle_extension_event(
            "prompt-observer",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::AGENT_PROMPT_CREATED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register");
        let content = tau_proto::InternalPromptContent::Data("spoken words".into())
            .with_audio(tau_proto::AudioReference {
                blob: tau_proto::BlobDescriptor::from_bytes(
                    b"OggS...",
                    tau_proto::BlobIdentity::anonymous(),
                )
                .expect("clip"),
            })
            .expect("bounded");
        h.handle_extension_event_inner(
            &crate::test_connection_id("capture"),
            Event::ExtInternalPromptSubmitRequest(tau_proto::ExtInternalPromptSubmitRequest {
                delivery_delay: Some(Duration::ZERO),
                agent_id,
                content,
                ctx_id: None,
                activation_kind: None,
            }),
        )
        .expect("submit");
        let Event::AgentPromptCreated(intercepted) = intercepted_payload(&interceptor).0 else {
            panic!("expected intercepted prompt")
        };
        assert!(!intercepted.context.has_audio());
        h.handle_extension_event(
            "prompt-observer",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release");
        let prompt = read_nth_prompt_created(&h, 0);
        assert_eq!(prompt.context.has_audio(), supported);
        assert!(prompt.context.flatten_iter().any(|item| matches!(item, ContextItem::Message(m)
            if m.role==tau_proto::ContextRole::ToolData
            && m.content.iter().any(|part| matches!(part,ContentPart::Text{text} if text.contains("spoken words")))
            && m.provider_content.len()==usize::from(supported))));
    }
}

/// Verify the ordinary model's frozen catalog and provider-facing text
/// through the locking extension, including a repaired call.
#[test]
fn direct_pi_files_use_public_names_and_shared_rendering() {
    let state = TempDir::new().expect("test state");
    let mut h = lock_loss::boot_locking_shell(state.path(), tau_proto::SessionStartReason::Initial);
    enable_test_role_tools(&mut h, &["read", "write", "edit"]);
    let cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    lock_loss::pump_until(&mut h, |h| h.agent_context_ready_for(&cid));
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("file tools".into()))
        .expect("start");
    let path = "new/fixture";
    let calls = [
        (
            "write",
            serde_json::json!({"path":path,"content":"one\ntwo\n"}),
            "created: true\nchanged: true\ntotal_bytes: 8",
        ),
        (
            "read",
            serde_json::json!({"path":path,"limit":1}),
            "next_offset: 2\n\none\n",
        ),
        (
            "edit",
            serde_json::json!({"path":path,"oldText":"two","newText":"2"}),
            "edits: 1\nchanged: true\ntotal_bytes: 6",
        ),
        ("read", serde_json::json!({"path":path,"offset":2}), "2\n"),
    ];
    for (index, (name, args, expected)) in calls.into_iter().enumerate() {
        let prompt = read_nth_prompt_created(&h, index);
        let id = format!("file-{index}");
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            &id,
            name,
            tau_proto::json_to_cbor(&args),
        ))
        .expect("dispatch");
        lock_loss::pump_until(&mut h, |h| {
            event_log_contains_any_source(h, |event| match event {
                Event::ProviderToolResult(r) if r.call_id.as_str() == id => {
                    assert_eq!(r.tool_name.as_str(), name);
                    assert_eq!(
                        tau_proto::ToolResponse::from_cbor(&r.result).render(),
                        expected
                    );
                    true
                }
                Event::ProviderToolError(e) if e.call_id.as_str() == id => panic!("{name}: {e:?}"),
                _ => false,
            })
        });
    }
    assert_eq!(
        std::fs::read(h.session_runtime.project_root.join(path)).expect("written file"),
        b"one\n2\n"
    );
    h.shutdown().expect("shutdown");
}
