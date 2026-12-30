//! Tests for agent lifecycle behavior.

use super::super::dispatch::{
    context_overflow_response, enable_remote_compaction_for_test_model, provider_text_response,
    provider_tool_response, rewrite_agent_records,
};
use super::*;
use crate::agent::OutputLengthContinuationState;
use crate::harness::{
    AgentPublishCompletion, CommittedGatedFinal, CommittedGatedFinalReducer,
    CommittedOutputLengthToolEffect, ConversationHeadSync, GatedFinalDisposition,
    PostCommitContinuation, RuntimeEventWait,
};

#[test]
fn agents_context_is_injected_when_agent_is_created() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let tools_connection_id = h
        .extension_connection_id("shell")
        .expect("shell")
        .to_owned();

    // Eager init at construction may have already appended a real
    // AGENTS.md (ext-shell walks the test cwd). Clear so we assert
    // only on the test-injected pair below.
    h.prompt_coordination.context_discovery.agents_files.clear();
    h.prompt_coordination
        .context_discovery
        .agents_files
        .push(DiscoveredAgentsFile {
            applies_to: None,
            scope: tau_proto::DiscoveryScope::Other,
            display_path: None,
            source_id: crate::test_connection_id(tools_connection_id.clone()),
            file_path: PathBuf::from("/repo/AGENTS.md"),
            content: "# Root\n- root rule\n".to_owned(),
        });
    h.prompt_coordination
        .context_discovery
        .agents_files
        .push(DiscoveredAgentsFile {
            applies_to: None,
            scope: tau_proto::DiscoveryScope::Other,
            display_path: None,
            source_id: crate::test_connection_id(tools_connection_id.clone()),
            file_path: PathBuf::from("/repo/pkg/AGENTS.md"),
            content: "# Package\n- package rule\n".to_owned(),
        });
    let _cid = ensure_test_user_agent(&mut h);

    let events = loaded_agent_events(&h, "s1");
    let bootstrap = events
        .iter()
        .rev()
        .find_map(|event| match event {
            Event::AgentInitializationContextSet(context)
                if context
                    .discovery_items
                    .iter()
                    .any(|item| item.identity.contains("/repo/pkg")) =>
            {
                assert!(
                    context.agents_message.is_none(),
                    "do not duplicate instruction bodies"
                );
                Some(
                    tau_proto::DiscoveryContextDelivery {
                        notice_only: false,
                        instruction_diffs: None,
                        workdirs: vec![],
                        scope: context
                            .discovery_items
                            .iter()
                            .map(tau_proto::DiscoveryContextItem::reference)
                            .collect(),
                        items: context.discovery_items.clone(),
                        updated: Vec::new(),
                    }
                    .render(),
                )
            }
            _ => None,
        })
        .expect("expected AGENTS.md initialization context");
    assert!(bootstrap.contains("<agents_md "));
    assert!(bootstrap.contains("path=\"/repo/pkg/AGENTS.md\""));
    assert!(bootstrap.contains("path=\"/repo/AGENTS.md\""));
    let root_pos = bootstrap.find("root rule").expect("root rule");
    let pkg_pos = bootstrap.find("package rule").expect("package rule");
    assert!(
        root_pos < pkg_pos,
        "broader file should appear before nested one"
    );

    h.shutdown().expect("shutdown");
}

/// A rejected planned-steer append must retain cancellation until the repaired
/// steer commits an owner and one Cancelled terminal.
#[test]
fn output_length_steer_append_failure_retains_pending_cancellation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "finish the task".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    let durable_agent_id = source.agent_id.to_string();
    let _interceptor = connect_test_tool(&mut h, "length-steer-interceptor");
    h.handle_extension_event(
        "length-steer-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_STEERED),
                EventSelector::Exact(tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register steer interceptor");

    h.handle_provider_response_finished(reasoning_only_length_response(&source, 17))
        .expect("length terminal accepted");
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "planned steer is intercepted"
    );
    assert!(h.agent_runtime.agent_registry.agents.values().any(|agent| {
        matches!(
            agent.turn.output_length_continuation,
            crate::agent::OutputLengthContinuationState::Planned(_)
        )
    }));
    assert!(h.agent_runtime.agent_registry.agents.values().any(|agent| {
        agent.identity.agent_id.as_ref() == Some(&source.agent_id)
            && agent.dispatch.in_flight_prompt.is_none()
    }));
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .agents
            .contains_key(&source.agent_prompt_id)
    );
    assert!(
        !h.provider_runtime
            .pending_prompts
            .contains_key(&source.agent_prompt_id)
    );
    h.config.selected_model = Some("changed/model".into());
    let cid = test_user_agent(&h);
    targeted_cancel::reject_stale(&mut h, &cid, source.agent_prompt_id.clone());
    let (requesting_ui_id, mut requesting_ui) = connect_socket_ui(&mut h);
    let (_observer_id, mut observer) = connect_socket_ui(&mut h);
    let cancel_baseline = h.runtime_io.event_log.next_seq();
    h.handle_cancel_prompt(
        &requesting_ui_id,
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: None,
        },
    );
    let notice = read_notice(&mut requesting_ui);
    assert_eq!(notice.purpose, tau_proto::NoticePurpose::Response);
    assert_eq!(notice.message, "cancelling current prompt");
    assert_no_message(&mut observer);
    assert_eq!(h.runtime_io.event_log.next_seq(), cancel_baseline);
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .any(|agent| agent.dispatch.pending_cancel.is_some()),
        "states: {:?}",
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .map(|agent| (
                &agent.turn.output_length_continuation,
                &agent.turn.turn_state
            ))
            .collect::<Vec<_>>()
    );
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "length-steer-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release planned steer into append failure");
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .values()
            .any(|entry| {
                matches!(
                    &entry.completion,
                    crate::harness::interception::AgentPublishCompletion::OutputLengthSteer { .. }
                )
            })
    );
    h.handle_extension_event(
        "length-steer-interceptor",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: Vec::new(),
        })),
    )
    .expect("retry retained planned steer");
    assert!(matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|pending| &pending.event),
        Some(Event::AgentInferenceDispatchStarted(owner))
            if owner.output_length_continuation.is_some()
    ));
    h.handle_extension_event(
        "length-steer-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit repaired successor owner");

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(&durable_agent_id)
        .expect("durable agent events");
    let (outer_turn_id, successor_agent_prompt_id) = records
        .iter()
        .find_map(|record| {
            let Event::ProviderResponseFinished(response) = &record.event else {
                return None;
            };
            let tau_proto::OutputLengthDisposition::ContinuationPlanned {
                outer_turn_id,
                successor_agent_prompt_id,
                ordinal: 1,
                limit: 1,
            } = &response.output_length_disposition
            else {
                return None;
            };
            assert_eq!(
                response
                    .usage
                    .as_ref()
                    .map(|usage| usage.response_received_tokens),
                Some(17)
            );
            Some((outer_turn_id.clone(), successor_agent_prompt_id.clone()))
        })
        .expect("durable continuation plan");
    let plan_index = records
        .iter()
        .position(|record| {
            matches!(
                record.event,
                Event::ProviderResponseFinished(ref response)
                    if matches!(
                        response.output_length_disposition,
                        tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
                    )
            )
        })
        .expect("plan position");
    let steer_index = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::AgentPromptSteered(steered)
                    if steered.internal_kind
                        == Some(tau_proto::InternalPromptKind::OutputLengthContinuation)
                        && steered.text == tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION
                        && steered.message_class == tau_proto::PromptMessageClass::Internal
                        && steered.submission_source
                            == tau_proto::PromptSubmissionSource::HarnessInternal
                        && steered.trusted_internal_spans
                            == vec![tau_proto::TrustedInternalSpan {
                                authority: tau_proto::ContextAuthority::System,
                                envelope: Some(tau_proto::SemanticEnvelope::OutputContinuation),
                                start: 0,
                                end: u32::try_from(
                                    tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION.len()
                                )
                                .expect("bounded instruction"),
                            }]
            )
        })
        .expect("exact trusted steer");
    let owner_index = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::AgentInferenceDispatchStarted(started)
                     if started.agent_prompt_id == successor_agent_prompt_id
                         && started.model == source.model
                        && started.output_length_continuation.as_ref().is_some_and(|owner| {
                            owner.outer_turn_id == outer_turn_id
                                && owner.source_agent_prompt_id == source.agent_prompt_id
                                && owner.ordinal == 1
                         })
            )
        })
        .unwrap_or_else(|| {
            panic!(
                "successor owner; events: {:?}",
                records
                    .iter()
                    .map(|record| record.event.name())
                    .collect::<Vec<_>>()
            )
        });
    assert!(plan_index < steer_index);
    assert!(steer_index < owner_index);
    assert!(
        !records.iter().any(|record| matches!(
            &record.event,
            Event::AgentPromptStarted(started)
                if started.agent_prompt_id == successor_agent_prompt_id
        )),
        "pending cancellation terminalizes after owner commit without dispatching"
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(&durable_agent_id)
        .expect("durable agent events after cancellation");
    assert!(
        records.iter().any(|record| matches!(
        &record.event,
        Event::ProviderResponseFinished(response)
            if response.agent_prompt_id == successor_agent_prompt_id
                && matches!(
                    response.output_length_disposition,
                    tau_proto::OutputLengthDisposition::ContinuationTerminal {
                        outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                        outer_turn_finish_owed: true,
                        ..
                    }
                )
        )),
        "events after cancellation: {:?}",
        records
            .iter()
            .map(|record| record.event.name())
            .collect::<Vec<_>>()
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .all(|agent| agent.dispatch.pending_cancel.is_none()),
        "committed cancellation terminal must release runtime cancellation"
    );
    h.shutdown().expect("shutdown");
}

/// Branch movement after a committed plan retries an append-rejected reserved
/// owner, arbitrates cancellation on the dormant lineage, isolates the selected
/// sibling, retires both activation forms, and leaves later work live without
/// materializing or dispatching the reserved successor.
#[test]
fn output_length_branch_move_finishes_dormant_lineage_without_dispatch() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(
        test_session_id("s1"),
        "branch before continuation".to_owned(),
    )
    .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    let cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    let _interceptor = connect_test_tool(&mut h, "dormant-length-interceptor");
    let _owner_interceptor = connect_test_tool(&mut h, "dormant-owner-interceptor");
    h.handle_extension_event(
        "dormant-length-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STEERED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register steer interceptor");
    h.handle_extension_event(
        "dormant-owner-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register owner interceptor");
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 7))
        .expect("planned response");
    assert!(h.runtime_io.publication.pending_intercept.is_some());

    let sibling = h
        .append_direct_agent_semantic_event(
            source.agent_id.as_str(),
            tau_core::AgentEventParent::Root,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: source.agent_id.clone(),
                text: "selected sibling".to_owned(),
                inference_activation: false,
                message_class: Default::default(),
            }),
        )
        .expect("append sibling")
        .selected_head_id
        .expect("sibling node");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("source agent")
        .identity
        .head = Some(sibling);
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: source.agent_id.clone(),
            head: tau_proto::AgentHead::Node(sibling),
        }),
    );
    h.handle_extension_event(
        "dormant-length-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release old selected-branch steer");
    while matches!(
        h.runtime_io.publication.pending_intercept.as_ref().map(|pending| &pending.event),
        Some(Event::AgentPromptSteered(steered))
            if steered.internal_kind
                == Some(tau_proto::InternalPromptKind::OutputLengthContinuation)
    ) {
        h.handle_extension_event(
            "dormant-length-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release exact dormant steer");
    }
    assert!(
        matches!(
            h.runtime_io.publication.pending_intercept.as_ref().map(|pending| &pending.event),
            Some(Event::AgentInferenceDispatchStarted(owner))
                if owner.output_length_continuation.is_some()
        ),
        "pending: {:?}",
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| pending.event.name())
    );
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: None,
        },
    );
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "dormant-owner-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release dormant owner into append rejection");
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: source.agent_id.clone(),
            head: tau_proto::AgentHead::Node(sibling),
        }),
    );
    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("durable harness owner")
        .signal_capacity_ready_for_test();
    let RuntimeEventWait::Event(event) = h.next_runtime_event() else {
        panic!("capacity recovery must wake the runtime loop");
    };
    let mut served_clients = 0;
    h.handle_runtime_event(event, &mut served_clients)
        .expect("capacity-ready retry");
    h.handle_disconnect(&crate::test_connection_id("dormant-length-interceptor"));
    h.handle_disconnect(&crate::test_connection_id("dormant-owner-interceptor"));

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("durable records");
    let successor = records
        .iter()
        .find_map(|record| match &record.event {
            Event::ProviderResponseFinished(response) => {
                let tau_proto::OutputLengthDisposition::ContinuationPlanned {
                    successor_agent_prompt_id,
                    ..
                } = &response.output_length_disposition
                else {
                    return None;
                };
                Some(successor_agent_prompt_id.clone())
            }
            _ => None,
        })
        .expect("reserved successor");
    let steer_index = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::AgentPromptSteered(steered)
                    if steered.internal_kind
                        == Some(tau_proto::InternalPromptKind::OutputLengthContinuation)
            )
        })
        .expect("dormant steer");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentPromptSteered(steered)
                    if steered.internal_kind
                        == Some(tau_proto::InternalPromptKind::OutputLengthContinuation)
            ))
            .count(),
        1
    );
    let owner_index = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::AgentInferenceDispatchStarted(owner)
                    if owner.agent_prompt_id == successor
                        && owner.output_length_continuation.is_some()
            )
        })
        .expect("dormant owner");
    let dormant_steer = records
        .iter()
        .find_map(|record| match &record.event {
            Event::AgentInferenceDispatchStarted(owner)
                if owner.agent_prompt_id == successor
                    && owner.output_length_continuation.is_some() =>
            {
                Some(owner.through)
            }
            _ => None,
        })
        .expect("dormant steer watermark");
    let failed_index = records
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == successor
                        && response.output_items.is_empty()
                        && matches!(
                            response.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                                outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                                outer_turn_finish_owed: true,
                                ..
                            }
                        )
            )
        })
        .expect("dormant failure");
    let finish_index = records
        .iter()
        .position(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
        .expect("owed finish");
    assert!(steer_index < owner_index);
    assert!(owner_index < failed_index);
    assert!(failed_index < finish_index);
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentInferenceDispatchStarted(owner)
                    if owner.agent_prompt_id == successor
                        && owner.output_length_continuation.is_some()
            ))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == successor
            ))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
            .count(),
        1
    );
    assert!(!records.iter().any(|record| matches!(
        &record.event,
        Event::AgentPromptStarted(started) if started.agent_prompt_id == successor
    )));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(prompt) if prompt.agent_prompt_id == successor))
            .count(),
        0
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid].identity.head,
        Some(sibling)
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .output_length_continuation,
        crate::agent::OutputLengthContinuationState::None
    ));
    assert!(
        matches!(
            h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
            AgentTurnState::Idle
        ),
        "state: {:?}",
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_none()
    );
    assert!(
        !h.runtime_io
            .publication
            .idle_dispatches
            .iter()
            .any(|dispatch| dispatch.cid == cid)
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    let selected_context = crate::prompt::assemble_prompt_context_from(
        h.session_runtime
            .agent_store
            .agent(source.agent_id.as_str())
            .expect("durable tree"),
        Some(sibling),
    );
    let selected_context = format!("{:?}", selected_context.context);
    assert!(!selected_context.contains("retained reasoning"));
    assert!(!selected_context.contains(tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION));
    assert!(!selected_context.contains("branch was deselected"));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::HarnessNotice(notice)
                    if notice.message.contains("dormant original branch")
            ))
            .count(),
        1
    );
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: source.agent_id.clone(),
            head: dormant_steer,
        }),
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        1,
        "reselecting the repaired branch cannot revive its retired activation"
    );
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: source.agent_id.clone(),
            head: tau_proto::AgentHead::Node(sibling),
        }),
    );
    h.submit_user_prompt(test_session_id("s1"), "later work".to_owned())
        .expect("submit later work");
    let later = read_nth_prompt_created(&h, 1);
    assert_ne!(later.agent_prompt_id, successor);
    h.shutdown().expect("shutdown");
}

/// Cold startup completes the next exact dormant repair after steer, owner, and
/// terminal crash cuts without materializing provider work.
#[test]
fn output_length_dormant_repair_resumes_each_cold_cut() {
    for (label, parked_event) in [
        (
            "steer",
            tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
        ),
        ("owner", tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
        ("terminal", tau_proto::EventName::AGENT_OUTER_TURN_FINISHED),
    ] {
        let td = TempDir::new().expect("tempdir");
        let source_agent_id;
        let successor;
        let selected_sibling;
        let cut_records;
        {
            let mut h = echo_harness(td.path()).expect("start");
            h.submit_user_prompt(test_session_id("s1"), format!("cold cut {label}"))
                .expect("submit");
            let source = read_nth_prompt_created(&h, 0);
            source_agent_id = source.agent_id.clone();
            let cid = h
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(source.agent_id.as_str())
                .cloned()
                .expect("source route");
            let steer_connection = format!("cold-{label}-steer");
            let target_connection = format!("cold-{label}-target");
            let _steer = connect_test_tool(&mut h, &steer_connection);
            let _target = connect_test_tool(&mut h, &target_connection);
            h.handle_extension_event(
                &steer_connection,
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(
                        tau_proto::EventName::AGENT_PROMPT_STEERED,
                    )],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("register steer cut");
            h.handle_provider_response_finished(reasoning_only_length_response(&source, 3))
                .expect("source plan");
            successor = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(source.agent_id.as_str())
                .expect("source records")
                .iter()
                .find_map(|record| match &record.event {
                    Event::ProviderResponseFinished(response) => {
                        match &response.output_length_disposition {
                            tau_proto::OutputLengthDisposition::ContinuationPlanned {
                                successor_agent_prompt_id,
                                ..
                            } => Some(successor_agent_prompt_id.clone()),
                            _ => None,
                        }
                    }
                    _ => None,
                })
                .expect("reserved successor");
            h.handle_extension_event(
                &target_connection,
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(parked_event.clone())],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("register target cut");
            let sibling = h
                .append_direct_agent_semantic_event(
                    source.agent_id.as_str(),
                    tau_core::AgentEventParent::Root,
                    Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                        discovery_context: None,
                        agent_id: source.agent_id.clone(),
                        text: "cold sibling".to_owned(),
                        inference_activation: false,
                        message_class: Default::default(),
                    }),
                )
                .expect("append sibling")
                .selected_head_id
                .expect("sibling");
            selected_sibling = sibling;
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("source agent")
                .identity
                .head = Some(sibling);
            h.publish_for_agent(
                &cid,
                Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                    agent_id: source.agent_id.clone(),
                    head: tau_proto::AgentHead::Node(sibling),
                }),
            );
            h.handle_extension_event(
                &steer_connection,
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(None),
                })),
            )
            .expect("commit dormant steer");
            while matches!(
                h.runtime_io
                    .publication
                    .pending_intercept
                    .as_ref()
                    .map(|pending| &pending.event),
                Some(Event::AgentPromptSteered(_))
            ) {
                h.handle_extension_event(
                    &steer_connection,
                    TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                        action: InterceptAction::Pass(None),
                    })),
                )
                .expect("commit exact dormant steer");
            }
            assert_eq!(
                h.runtime_io
                    .publication
                    .pending_intercept
                    .as_ref()
                    .map(|pending| pending.event.name()),
                Some(parked_event),
                "{label} cut must park the next fact"
            );
            cut_records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(source.agent_id.as_str())
                .expect("cold cut records")
                .to_vec();
            h.shutdown().expect("shutdown before journal cut");
        }
        let journal_path = td
            .path()
            .join("agents")
            .join(source_agent_id.as_str())
            .join("events.cbor");
        let mut journal = File::create(&journal_path).expect("rewrite crash cut");
        for record in &cut_records {
            let mut encoded = Vec::new();
            ciborium::into_writer(record, &mut encoded).expect("encode cut record");
            journal
                .write_all(&(encoded.len() as u64).to_le_bytes())
                .expect("write cut length");
            journal.write_all(&encoded).expect("write cut record");
        }
        journal.sync_all().expect("sync crash cut");

        let mut restored =
            echo_harness_with_start_reason("s1", td.path(), tau_proto::SessionStartReason::Resume)
                .expect("cold restore");
        let records = restored
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(source_agent_id.as_str())
            .expect("restored records");
        let steer_count = records
            .iter()
            .filter(|record| {
                matches!(
                    &record.event,
                    Event::AgentPromptSteered(steered)
                        if steered.internal_kind
                            == Some(tau_proto::InternalPromptKind::OutputLengthContinuation)
                )
            })
            .count();
        let owner_count = records
            .iter()
            .filter(|record| {
                matches!(
                    &record.event,
                    Event::AgentInferenceDispatchStarted(started)
                        if started.agent_prompt_id == successor
                )
            })
            .count();
        let terminal_count = records
            .iter()
            .filter(|record| {
                matches!(
                    &record.event,
                    Event::ProviderResponseFinished(response)
                        if response.agent_prompt_id == successor
                            && matches!(
                                response.output_length_disposition,
                                tau_proto::OutputLengthDisposition::ContinuationTerminal {
                                    outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                                    ..
                                }
                            )
                )
            })
            .count();
        let finish_count = records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
            .count();
        assert_eq!(
            (steer_count, owner_count, terminal_count, finish_count),
            (1, 1, 1, 1)
        );
        let cut_owner_count = cut_records
            .iter()
            .filter(|record| {
                matches!(
                    &record.event,
                    Event::AgentInferenceDispatchStarted(started)
                        if started.agent_prompt_id == successor
                )
            })
            .count();
        let cut_terminal_count = cut_records
            .iter()
            .filter(|record| {
                matches!(
                    &record.event,
                    Event::ProviderResponseFinished(response)
                        if response.agent_prompt_id == successor
                )
            })
            .count();
        let cut_finish_count = cut_records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
            .count();
        assert_eq!(
            (cut_owner_count, cut_terminal_count, cut_finish_count),
            match label {
                "steer" => (0, 0, 0),
                "owner" => (1, 0, 0),
                "terminal" => (1, 1, 0),
                _ => unreachable!("known cold cut"),
            }
        );
        let restored_cid = restored
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(source_agent_id.as_str())
            .expect("restored route");
        assert_eq!(
            restored.agent_runtime.agent_registry.agents[restored_cid]
                .identity
                .head,
            Some(selected_sibling)
        );
        assert!(!records.iter().any(|record| matches!(
            &record.event,
            Event::AgentPromptStarted(started) if started.agent_prompt_id == successor
        )));
        assert_eq!(
            event_log_events(&restored)
                .iter()
                .filter(|event| matches!(
                    event,
                    Event::HarnessNotice(notice)
                        if notice.message.contains("dormant original branch")
                ))
                .count(),
            1,
            "{label} cut notices: {:?}",
            event_log_events(&restored)
                .iter()
                .filter_map(|event| match event {
                    Event::HarnessNotice(notice) => Some(notice.message.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        );
        assert!(!event_log_events(&restored).iter().any(|event| matches!(
            event,
            Event::AgentPromptCreated(prompt) if prompt.agent_prompt_id == successor
        )));
        restored.shutdown().expect("restored shutdown");
    }
}

/// Branch movement after successor prompt-start leaves the already-dispatched
/// owner as the sole terminal authority and never mints a synthetic failure.
#[test]
fn output_length_post_start_branch_move_waits_for_real_terminal() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "already dispatched".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 5))
        .expect("source plan");
    let successor = read_nth_prompt_created(&h, 1);
    let cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    let sibling = h
        .append_direct_agent_semantic_event(
            source.agent_id.as_str(),
            tau_core::AgentEventParent::Root,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: source.agent_id.clone(),
                text: "post-start sibling".to_owned(),
                inference_activation: false,
                message_class: Default::default(),
            }),
        )
        .expect("append sibling")
        .selected_head_id
        .expect("sibling node");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("source agent")
        .identity
        .head = Some(sibling);
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: source.agent_id.clone(),
            head: tau_proto::AgentHead::Node(sibling),
        }),
    );
    let sibling_usage_before = h.agent_runtime.agent_registry.agents[&cid]
        .execution
        .context_input_tokens;
    let _finish_interceptor = connect_test_tool(&mut h, "post-start-finish-interceptor");
    h.handle_extension_event(
        "post-start-finish-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_OUTER_TURN_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register finish cut");
    let mut terminal = provider_text_response(
        &successor.agent_prompt_id,
        successor.agent_id.clone(),
        "real terminal",
    );
    terminal.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 99,
        response_received_tokens: 7,
        ..Default::default()
    });
    h.handle_provider_response_finished(terminal)
        .expect("real successor terminal");
    assert!(matches!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| &pending.event),
        Some(Event::AgentOuterTurnFinished(_))
    ));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .execution
            .context_input_tokens,
        sibling_usage_before
    );

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("durable records");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == successor.agent_prompt_id
            ))
            .count(),
        1
    );
    assert!(!records.iter().any(|record| matches!(
        &record.event,
        Event::ProviderResponseFinished(response)
            if response.agent_prompt_id == successor.agent_prompt_id
                && matches!(
                    response.output_length_disposition,
                    tau_proto::OutputLengthDisposition::ContinuationTerminal {
                        outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                        ..
                    }
                )
    )));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid].identity.head,
        Some(sibling)
    );
    assert!(
        !records
            .iter()
            .any(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
    );
    h.shutdown().expect("shutdown at missing finish");
    drop(h);
    let mut restored =
        echo_harness_with_start_reason("s1", td.path(), tau_proto::SessionStartReason::Resume)
            .expect("cold finish repair");
    let restored_cid = restored
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("restored route");
    assert_eq!(
        restored.agent_runtime.agent_registry.agents[&restored_cid]
            .execution
            .context_input_tokens,
        sibling_usage_before
    );
    assert!(
        restored
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(source.agent_id.as_str())
            .expect("restored records")
            .iter()
            .any(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
    );
    restored.shutdown().expect("restored shutdown");
}

/// Cancellation while the reserved context rejection is intercepted rewrites
/// that response into the sole canonical Cancelled continuation terminal. It
/// closes the outer turn without claiming or delivering compaction work.
#[test]
fn output_length_reactive_rejection_cancelled_before_commit_never_dispatches() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    h.submit_user_prompt(test_session_id("s1"), "cancel recovery".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 3))
        .expect("source plan");
    let successor = read_nth_prompt_created(&h, 1);
    let _interceptor = connect_test_tool(&mut h, "reactive-rejection-interceptor");
    h.handle_extension_event(
        "reactive-rejection-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register rejection interceptor");
    h.handle_provider_response_finished(context_overflow_response(&successor))
        .expect("park rejection");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: Some(successor.agent_prompt_id.clone()),
        },
    );
    h.handle_extension_event(
        "reactive-rejection-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit rejection after cancellation");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("records");
    assert!(!records.iter().any(|record| matches!(
        record.event,
        Event::AgentStandaloneCompactionStarted(_) | Event::AgentStandaloneCompactionFailed(_)
    )));
    let cancelled = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == successor.agent_prompt_id
                    && matches!(
                        response.output_length_disposition,
                        tau_proto::OutputLengthDisposition::ContinuationTerminal {
                            outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                            outer_turn_finish_owed: true,
                            ..
                        }
                    ) =>
            {
                Some(response)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let cancellation_trace = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == successor.agent_prompt_id =>
            {
                Some("cancelled terminal")
            }
            Event::AgentStandaloneCompactionStarted(_) => Some("start"),
            Event::AgentStandaloneCompactionFailed(_) => Some("failure"),
            Event::AgentOuterTurnFinished(_) => Some("outer-turn finish"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        cancellation_trace,
        ["cancelled terminal", "outer-turn finish"],
        "cancellation must replace the parked recovery reducer before commit"
    );
    assert_eq!(cancelled.len(), 1);
    assert!(cancelled[0].output_items.is_empty());
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                record.event,
                Event::AgentOuterTurnFinished(tau_proto::AgentOuterTurnFinished {
                    automatic_compaction_decision: None,
                    disposition: tau_proto::AgentOuterTurnDisposition::Settled,
                    ..
                })
            ))
            .count(),
        1
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .all(|agent| agent.dispatch.pending_cancel.is_none())
    );
    assert!(!event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::HarnessNotice(notice)
            if notice.message.contains("model")
                || notice.message.contains("policy")
                || notice.message.contains("branch")
    )));
    h.shutdown().expect("shutdown");
}

/// A selected sibling committed while the reserved context rejection is parked
/// remains selected; releasing the rejection records one stale recovery failure
/// and never delivers compaction work.
#[test]
fn output_length_reactive_rejection_parked_across_branch_move_fails_closed() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    h.submit_user_prompt(test_session_id("s1"), "move during recovery".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 3))
        .expect("source plan");
    let successor = read_nth_prompt_created(&h, 1);
    let cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    let _interceptor = connect_test_tool(&mut h, "reactive-branch-interceptor");
    h.handle_extension_event(
        "reactive-branch-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
                EventSelector::Exact(tau_proto::EventName::AGENT_STANDALONE_COMPACTION_FAILED),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register rejection interceptor");
    h.handle_provider_response_finished(context_overflow_response(&successor))
        .expect("park rejection");
    let sibling = h
        .append_direct_agent_semantic_event(
            source.agent_id.as_str(),
            tau_core::AgentEventParent::Root,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: source.agent_id.clone(),
                text: "selected recovery sibling".to_owned(),
                inference_activation: false,
                message_class: Default::default(),
            }),
        )
        .expect("append sibling")
        .selected_head_id
        .expect("sibling node");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("source agent")
        .identity
        .head = Some(sibling);
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: source.agent_id.clone(),
            head: tau_proto::AgentHead::Node(sibling),
        }),
    );
    h.handle_extension_event(
        "reactive-branch-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit off-selected rejection");
    assert!(matches!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| &pending.event),
        Some(Event::AgentStandaloneCompactionFailed(failed))
            if failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch
    ));
    reject_next_semantic_admission(&h);
    let pending = h
        .runtime_io
        .publication
        .pending_intercept
        .take()
        .expect("parked off-branch failure");
    h.advance_pending_intercept(pending, InterceptAction::Pass(None));
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    let (navigation_ui_id, _navigation_ui) = connect_socket_ui(&mut h);
    h.handle_ui_navigate_tree(
        &navigation_ui_id,
        tau_proto::UiNavigateTree {
            session_id: test_session_id("s1"),
            target_agent_id: Some(source.agent_id.clone()),
            target: tau_proto::UiTreeNavigationTarget::Root,
        },
    )
    .expect("navigate back to owed root");
    h.drain_deferred_publishes();
    h.drain_publish_idle_dispatches();
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid].identity.head,
        Some(sibling)
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    h.handle_ui_navigate_tree(
        &navigation_ui_id,
        tau_proto::UiNavigateTree {
            session_id: test_session_id("s1"),
            target_agent_id: Some(source.agent_id.clone()),
            target: tau_proto::UiTreeNavigationTarget::Root,
        },
    )
    .expect("reselect owed root after retry");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid].identity.head,
        None
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("records");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                record.event,
                Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                    head: tau_proto::AgentHead::Root,
                    ..
                })
            ))
            .count(),
        2
    );
    let failures = records
        .iter()
        .filter(|record| {
            matches!(
                &record.event,
                Event::AgentStandaloneCompactionFailed(failed)
                    if failed.reason
                        == tau_proto::StandaloneCompactionFailureReason::StaleBranch
            )
        })
        .collect::<Vec<_>>();
    let stale_trace = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == successor.agent_prompt_id =>
            {
                Some("rejection")
            }
            Event::AgentStandaloneCompactionStarted(_) => Some("start"),
            Event::AgentStandaloneCompactionFailed(failed)
                if failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch =>
            {
                Some("stale failure")
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        stale_trace,
        ["rejection", "start", "stale failure"],
        "the committed rejection must reduce through its durable claim to one stale failure"
    );
    assert_eq!(
        failures.len(),
        1,
        "off-branch records: {:?}",
        event_log_events(&h)
            .iter()
            .filter_map(|event| match event {
                Event::HarnessNotice(notice) => Some(notice.message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(failures[0].parent, tau_core::AgentEventParent::Root);
    drop(h);
    wait_for_session_unlock(td.path(), "s1");
    let resumed =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("cold replay");
    let resumed_cid = resumed
        .runtime_agent_id_for_target_agent(Some(source.agent_id.as_str()))
        .expect("resumed agent");
    assert_eq!(
        resumed.agent_runtime.agent_registry.agents[&resumed_cid]
            .identity
            .head,
        None
    );
    let replayed_records = resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("replayed records");
    let replayed_trace = replayed_records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == successor.agent_prompt_id =>
            {
                Some("rejection")
            }
            Event::AgentStandaloneCompactionStarted(_) => Some("start"),
            Event::AgentStandaloneCompactionFailed(failed)
                if failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch =>
            {
                Some("stale failure")
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        replayed_trace,
        ["rejection", "start", "stale failure"],
        "cold replay must preserve the exact committed reducer trace without rerunning it"
    );
    let replayed = replayed_records
        .into_iter()
        .filter(|record| {
            matches!(
                &record.event,
                Event::AgentStandaloneCompactionFailed(failed)
                    if failed.reason
                        == tau_proto::StandaloneCompactionFailureReason::StaleBranch
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].parent, tau_core::AgentEventParent::Root);
}

/// Cancellation while an off-branch reactive Start or its staged failure is
/// parked rewrites the one retained failure to Cancelled before commit.
#[test]
fn output_length_reactive_staged_failure_arbitrates_cancellation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    h.submit_user_prompt(test_session_id("s1"), "cancel staged recovery".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 3))
        .expect("source plan");
    let successor = read_nth_prompt_created(&h, 1);
    let cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    let _response_interceptor = connect_test_tool(&mut h, "staged-response");
    let _transaction_interceptor = connect_test_tool(&mut h, "staged-transaction");
    h.handle_extension_event(
        "staged-response",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register response intercept");
    h.handle_extension_event(
        "staged-transaction",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::AGENT_STANDALONE_COMPACTION_STARTED),
                EventSelector::Exact(tau_proto::EventName::AGENT_STANDALONE_COMPACTION_FAILED),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register transaction intercept");
    h.handle_provider_response_finished(context_overflow_response(&successor))
        .expect("park response");
    let sibling = h
        .append_direct_agent_semantic_event(
            source.agent_id.as_str(),
            tau_core::AgentEventParent::Root,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: source.agent_id.clone(),
                text: "cancel sibling".to_owned(),
                inference_activation: false,
                message_class: Default::default(),
            }),
        )
        .expect("append sibling")
        .selected_head_id
        .expect("sibling");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("source agent")
        .identity
        .head = Some(sibling);
    h.handle_extension_event(
        "staged-response",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit response");
    assert!(matches!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| &pending.event),
        Some(Event::AgentStandaloneCompactionStarted(_))
    ));
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: Some(successor.agent_prompt_id.clone()),
        },
    );
    h.handle_extension_event(
        "staged-transaction",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit start");
    assert!(matches!(
        h.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .map(|pending| &pending.event),
        Some(Event::AgentStandaloneCompactionFailed(_))
    ));
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: Some(successor.agent_prompt_id),
        },
    );
    h.handle_extension_event(
        "staged-transaction",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit failure");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("records");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentStandaloneCompactionFailed(failed)
                    if failed.reason
                        == tau_proto::StandaloneCompactionFailureReason::Cancelled
            ))
            .count(),
        1
    );
    assert!(!records.iter().any(|record| matches!(
        &record.event,
        Event::AgentStandaloneCompactionFailed(failed)
            if failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch
    )));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_none()
    );
    h.shutdown().expect("shutdown");
}

/// The semantic-capacity incident must retain the exact rejected settled
/// finish, omit the rejected provisional successor, wake without extension
/// traffic, and replay one recovered finish plus one fresh successor.
#[test]
fn semantic_capacity_incident_retries_finish_and_fresh_successor_once() {
    assert_semantic_capacity_incident_recovery(false);
}

/// Unrelated extension traffic queued before the capacity wake must consume the
/// exact retry owner immediately, and the later wake must not duplicate work.
#[test]
fn semantic_capacity_incident_with_unrelated_frame_before_wake() {
    assert_semantic_capacity_incident_recovery(true);
}

/// Exercises the same canonical recovery and replay cuts with and without an
/// unrelated extension frame ahead of the final capacity wake.
fn assert_semantic_capacity_incident_recovery(unrelated_frame_before_wake: bool) {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let _interceptor = connect_test_tool(&mut h, "length-finish-interceptor");
    let _dispatch_interceptor = connect_test_tool(&mut h, "capacity-dispatch-interceptor");
    h.handle_extension_event(
        "length-finish-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_OUTER_TURN_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register finish interceptor");
    h.submit_user_prompt(test_session_id("s1"), "finish with retry".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    let source_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 5))
        .expect("source response");
    let successor = read_nth_prompt_created(&h, 1);
    let mut completed = provider_text_response(
        &successor.agent_prompt_id,
        successor.agent_id.clone(),
        "done",
    );
    completed.usage = Some(tau_proto::ProviderTokenUsage {
        response_received_tokens: 7,
        ..Default::default()
    });
    h.handle_provider_response_finished(completed)
        .expect("successor response");
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "settled finish is parked"
    );

    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "length-finish-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release finish into append failure");
    let retained_outer_turn_id = h
        .agent_runtime
        .agent_registry
        .agents
        .values()
        .find_map(|agent| match &agent.turn.outer_turn {
            OuterTurnRuntimeState::FinishRetry(outer_turn_id)
                if matches!(
                    agent.turn.output_length_continuation,
                    OutputLengthContinuationState::Spent { .. }
                ) =>
            {
                Some(outer_turn_id.clone())
            }
            _ => None,
        })
        .expect("append rejection retains exact finish");
    assert!(
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("durable harness owner")
            .wait_for_latest_durability_for_test(Duration::from_secs(2))
            == tau_core::DurabilityBarrierOutcome::Durable,
        "durable prefix reaches the abrupt-cut oracle"
    );
    let abrupt_cut = tau_core::AgentStore::open(td.path().join("agents"))
        .expect("read-only abrupt-cut cold replay");
    assert!(
        abrupt_cut
            .snapshot_agent_events_for_test(source.agent_id.as_str())
            .expect("abrupt-cut agent")
            .iter()
            .all(|record| !matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id == retained_outer_turn_id
            )),
        "cold replay exposes only the durable prefix and cannot reconstruct FinishRetry"
    );
    h.runtime_io
        .publication
        .interceptors
        .remove_connection(&crate::test_connection_id("length-finish-interceptor"));
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "capacity-dispatch-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("ordinary extension progress retries the retained finish");
    assert!(h.agent_runtime.agent_registry.agents.values().any(|agent| {
        matches!(
            &agent.turn.outer_turn,
            OuterTurnRuntimeState::FinishRetry(outer_turn_id)
                if outer_turn_id == &retained_outer_turn_id
        )
    }));
    assert!(
        h.runtime_io.publication.pending_intercept.is_none(),
        "ordinary progress must preserve retry ownership after the second Full"
    );
    h.submit_user_prompt(test_session_id("s1"), "new work".to_owned())
        .expect("queue work behind finish");
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2,
        "new work remains deferred while the old finish is retryable"
    );
    let rejected_prompt_index = h.agent_runtime.agent_registry.agents[&source_cid]
        .dispatch
        .next_prompt_index;
    let rejected_prompt_id =
        tau_proto::AgentPromptId::parse(format!("ap-{}-{rejected_prompt_index}", source.agent_id))
            .expect("rejected prompt id");
    let fresh_prompt_id = tau_proto::AgentPromptId::parse(format!(
        "ap-{}-{}",
        source.agent_id,
        rejected_prompt_index + 1
    ))
    .expect("fresh prompt id");
    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("durable harness owner")
        .signal_capacity_ready_for_test();
    let RuntimeEventWait::Event(event) = h.next_runtime_event() else {
        panic!("capacity recovery must wake the runtime loop");
    };
    let mut served_clients = 0;
    h.handle_runtime_event(event, &mut served_clients)
        .expect("capacity-ready retry");
    h.handle_disconnect(&crate::test_connection_id("length-finish-interceptor"));
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "fresh successor dispatch is parked immediately before semantic admission"
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .dispatch
            .next_prompt_index,
        rejected_prompt_index + 1,
        "parking the provisional dispatch must not claim its successor"
    );
    let expected_through = match h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .map(|pending| &pending.event)
    {
        Some(Event::AgentInferenceDispatchStarted(started)) => {
            assert_eq!(started.agent_prompt_id, rejected_prompt_id);
            started.through
        }
        pending => panic!("expected provisional dispatch, got {pending:?}"),
    };
    h.runtime_io
        .publication
        .interceptors
        .remove_connection(&crate::test_connection_id("capacity-dispatch-interceptor"));
    reject_semantic_admissions(&h, 2);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .dispatch
            .next_prompt_index,
        rejected_prompt_index + 1,
        "arming admission rejection must not claim another correlation"
    );
    h.handle_extension_event(
        "capacity-dispatch-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release provisional successor into Full");
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2,
        "the rejected provisional successor must not become canonical"
    );
    assert!(
        h.agent_runtime.agent_registry.agents.values().all(|agent| {
            !matches!(
                agent.turn.outer_turn,
                crate::agent::OuterTurnRuntimeState::FinishInFlight(_)
                    | crate::agent::OuterTurnRuntimeState::FinishRetry(_)
            )
        }),
        "states: {:?}, intercept: {:?}",
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .map(|agent| (
                &agent.turn.outer_turn,
                &agent.turn.output_length_continuation,
            ))
            .collect::<Vec<_>>(),
        h.runtime_io.publication.pending_intercept.is_some()
    );
    let full_event = h.expand_component_ingress_wake(
        h.runtime_io
            .rx
            .try_recv()
            .expect("capacity-Full progress edge"),
    );
    assert!(matches!(
        full_event,
        HarnessEvent::Command(crate::harness::HarnessCommand::SemanticPersistenceProgress)
    ));
    h.handle_runtime_event(full_event, &mut served_clients)
        .expect("observe capacity-Full edge before recovery");
    if unrelated_frame_before_wake {
        let message = HarnessInputMessage::Subscribe(tau_proto::Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: Vec::new(),
        });
        let frame_bytes = tau_proto::ProtocolMessageBytes::new(
            tau_proto::encode_message_to_vec(&message)
                .expect("encode unrelated subscription")
                .len() as u64,
        )
        .expect("nonempty subscription frame");
        h.runtime_io
            .tx
            .send(HarnessEvent::FromConnection {
                connection_id: crate::test_connection_id("capacity-dispatch-interceptor"),
                message: Box::new(message),
                frame_bytes,
                decoded_at: Instant::now(),
            })
            .expect("queue unrelated frame before wake");
    }
    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("durable harness owner")
        .signal_capacity_ready_for_test();
    let RuntimeEventWait::Event(event) = h.next_runtime_event() else {
        panic!("dispatch capacity recovery must wake the runtime loop");
    };
    if unrelated_frame_before_wake {
        assert!(matches!(
            &event,
            HarnessEvent::FromConnection { connection_id, .. }
                if connection_id == &crate::test_connection_id("capacity-dispatch-interceptor")
        ));
    } else {
        assert!(matches!(
            &event,
            HarnessEvent::Command(crate::harness::HarnessCommand::SemanticPersistenceProgress)
        ));
    }
    h.handle_runtime_event(event, &mut served_clients)
        .expect("dispatch capacity-ready progress");
    assert!(
        h.runtime_io
            .publication
            .capacity_rejected_activations
            .is_empty(),
        "capacity wake consumes the exact retained activation owner; turn_idle={}, pending_intercept={}, deferred={}, idle={}, agent={:?}",
        h.session_runtime.turn_state.is_idle(),
        h.runtime_io.publication.pending_intercept.is_some(),
        h.runtime_io.publication.deferred.len(),
        h.runtime_io.publication.idle_dispatches.len(),
        h.agent_runtime.agent_registry.agents[&source_cid]
    );
    if unrelated_frame_before_wake {
        let RuntimeEventWait::Event(event) = h.next_runtime_event() else {
            panic!("capacity wake remains queued after unrelated frame");
        };
        assert!(matches!(
            &event,
            HarnessEvent::Command(crate::harness::HarnessCommand::SemanticPersistenceProgress)
        ));
        h.handle_runtime_event(event, &mut served_clients)
            .expect("later capacity wake cannot dispatch twice");
    }
    let next = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentPromptCreated(created) => Some(created),
            _ => None,
        })
        .nth(2)
        .unwrap_or_else(|| {
            panic!(
                "fresh prompt missing; agent={:?}, events={:?}",
                h.agent_runtime.agent_registry.agents[&source_cid],
                event_log_events(&h)
                    .iter()
                    .map(Event::name)
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(next.agent_prompt_id, fresh_prompt_id);
    assert!(event_log_events(&h).iter().all(|event| match event {
        Event::AgentPromptCreated(created) => created.agent_prompt_id != rejected_prompt_id,
        Event::AgentInferenceDispatchStarted(started) => {
            started.agent_prompt_id != rejected_prompt_id
        }
        Event::AgentPromptStarted(started) => started.agent_prompt_id != rejected_prompt_id,
        _ => true,
    }));
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty(),
        "recovered finish and fresh successor leave no retained completion owner"
    );
    assert_eq!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(source.agent_id.as_str())
            .expect("durable events after retry")
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id == retained_outer_turn_id
                        && finished.disposition
                            == tau_proto::AgentOuterTurnDisposition::Settled
            ))
            .count(),
        1
    );
    let durable_events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("durable events after retry");
    for prompt_id in [
        &source.agent_prompt_id,
        &successor.agent_prompt_id,
        &fresh_prompt_id,
    ] {
        assert_eq!(
            durable_events
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    Event::AgentInferenceDispatchStarted(started)
                        if &started.agent_prompt_id == prompt_id
                ))
                .count(),
            1,
            "each source, continuation, and fresh dispatch commits once"
        );
    }
    for prompt_id in [&source.agent_prompt_id, &successor.agent_prompt_id] {
        assert_eq!(
            durable_events
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    Event::ProviderResponseFinished(response)
                        if &response.agent_prompt_id == prompt_id
                ))
                .count(),
            1,
            "each injected terminal becomes canonical once"
        );
    }
    let fresh_dispatch = durable_events
        .iter()
        .find(|record| {
            matches!(
                &record.event,
                Event::AgentInferenceDispatchStarted(started)
                    if started.agent_prompt_id == fresh_prompt_id
            )
        })
        .expect("fresh successor checkpoint");
    let Event::AgentInferenceDispatchStarted(fresh_started) = &fresh_dispatch.event else {
        unreachable!("matched fresh dispatch")
    };
    assert_eq!(
        fresh_started.activation_cut, expected_through,
        "fresh successor starts after the exact rejected activation parent"
    );
    let tau_proto::AgentHead::Node(expected_parent) = expected_through else {
        panic!("queued user activation must own a node parent");
    };
    let tau_proto::AgentHead::Node(fresh_through) = fresh_started.through else {
        panic!("fresh successor must cover the newly folded activation node");
    };
    assert_eq!(
        h.session_runtime
            .agent_store
            .agent(source.agent_id.as_str())
            .and_then(|tree| tree.node(fresh_through))
            .and_then(|node| node.parent_id),
        Some(expected_parent),
        "fresh successor extends exactly the rejected activation parent"
    );
    assert_eq!(
        fresh_dispatch.parent,
        tau_core::AgentEventParent::Under(fresh_through)
    );
    h.shutdown().expect("shutdown");
    let live_records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("live records after clean drain")
        .to_vec();
    drop(h);
    wait_for_session_unlock(td.path(), "s1");
    let resumed =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("cold resume after recovered finish");
    let cold_records = resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("cold records");
    let cold_prefix = cold_records
        .get(..live_records.len())
        .expect("resume retains the complete pre-resume journal");
    assert_eq!(
        cold_prefix, live_records,
        "clean recovery must replay the exact accepted records before resume facts"
    );
    assert_eq!(
        cold_records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id == retained_outer_turn_id
            ))
            .count(),
        1
    );
}

/// One recovery must chain every exact retained activation owner without
/// requiring unrelated extension progress.
#[test]
fn semantic_capacity_recovery_chains_plural_exact_activation_owners() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    let session = h.session_runtime.current_session_id.clone();
    let role = h.config.selected_role.clone();
    let first = h.create_durable_user_agent(session.clone(), &role);
    let second = h.create_durable_user_agent(session, &role);
    for cid in [&first, &second] {
        seed_capacity_rejected_activation(&mut h, cid);
    }

    h.retry_capacity_rejected_activations();
    assert_eq!(
        h.runtime_io.publication.capacity_rejected_activations.len(),
        1,
        "one bounded retry retires exactly one owner"
    );
    let mut chained = 0;
    for event in h.runtime_io.rx.try_iter().take(8) {
        if matches!(
            h.expand_component_ingress_wake(event),
            HarnessEvent::Command(
                crate::harness::HarnessCommand::SemanticPersistenceActivationRetry
            )
        ) {
            chained += 1;
        }
    }
    assert_eq!(
        chained, 1,
        "first commit queues exactly one next-owner retry"
    );
    h.retry_capacity_rejected_activations();
    assert!(
        h.runtime_io
            .publication
            .capacity_rejected_activations
            .is_empty()
    );
    let started = event_log_events(&h)
        .iter()
        .filter(|event| matches!(event, Event::AgentInferenceDispatchStarted(_)))
        .count();
    assert_eq!(started, 2, "each retained owner commits exactly once");
}

/// A retained owner whose selected head diverges must retire without
/// dispatching its replacement or consuming unrelated runnable authority.
#[test]
fn semantic_capacity_retry_retires_divergent_owner_without_overtaking() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    let session = h.session_runtime.current_session_id.clone();
    let role = h.config.selected_role.clone();
    let retained = h.create_durable_user_agent(session.clone(), &role);
    let unrelated = h.create_durable_user_agent(session, &role);
    seed_capacity_rejected_activation(&mut h, &retained);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&unrelated)
        .expect("unrelated agent")
        .dispatch
        .pending_replay_activation = true;
    let durable_id = durable_agent_id_for_conversation(&h, &retained);
    let moved = h
        .append_direct_agent_semantic_event(
            durable_id.as_str(),
            tau_core::AgentEventParent::Root,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: durable_id.clone(),
                text: "divergent head".to_owned(),
                inference_activation: false,
                message_class: Default::default(),
            }),
        )
        .expect("append divergent head")
        .selected_head_id
        .expect("divergent node");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&retained)
        .expect("retained agent")
        .identity
        .head = Some(moved);

    h.retry_capacity_rejected_activations();
    assert!(
        h.runtime_io
            .publication
            .capacity_rejected_activations
            .is_empty(),
        "divergent capacity owner is retired"
    );
    assert!(
        !h.agent_runtime.agent_registry.agents[&retained]
            .dispatch
            .pending_replay_activation
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&unrelated]
            .dispatch
            .pending_replay_activation,
        "narrow retry leaves unrelated runnable authority untouched"
    );
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentInferenceDispatchStarted(_)))
    );
}

/// Installs one exact retained capacity owner without provider traffic.
fn seed_capacity_rejected_activation(h: &mut Harness, cid: &AgentId) {
    let durable_id = durable_agent_id_for_conversation(h, cid);
    let through = h.agent_runtime.agent_registry.agents[cid]
        .identity
        .head
        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
    let selection = h
        .select_inference_dispatch(cid, Some(through))
        .expect("exact retained selection");
    let owner = tau_proto::AgentInferenceDispatchStarted {
        agent_id: durable_id,
        transaction_id: None,
        agent_prompt_id: tau_proto::AgentPromptId::parse("ap-retained-0")
            .expect("synthetic prompt id"),
        through,
        model: selection.model,
        operation: selection.operation,
        activation_cut: selection.activation_cut,
        output_length_continuation: None,
    };
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(cid)
        .expect("retained agent")
        .dispatch
        .pending_replay_activation = true;
    h.runtime_io
        .publication
        .capacity_rejected_activations
        .insert(cid.clone(), owner);
}

/// Cancellation accepted while a post-start route failure is parked must
/// rewrite the one canonical terminal to Cancelled without duplicating
/// prompt-start.
#[test]
fn output_length_post_start_route_failure_race_prefers_cancelled_once() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "post-start route loss".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    let source_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    h.report_agent_work_status(
        &source_cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "route-bound work".to_owned(),
        )
        .expect("working report"),
    )
    .expect("record working status");
    let _interceptor = connect_test_tool(&mut h, "length-created-interceptor");
    h.handle_extension_event(
        "length-created-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_CREATED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register prompt-created interceptor");
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 5))
        .expect("source length response");
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "successor delivery is parked"
    );
    h.provider_runtime.model_routes.remove(&source.model);
    h.runtime_io
        .publication
        .interceptors
        .replace_for_connection(
            &crate::test_connection_id("length-created-interceptor"),
            crate::test_extension_name("length-created-interceptor"),
            vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            InterceptionPriority::new(0),
        );
    h.handle_extension_event(
        "length-created-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release successor after route loss");
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "local Failed terminal is parked"
    );
    let successor_id = match &h.agent_runtime.agent_registry.agents[&source_cid]
        .turn
        .output_length_continuation
    {
        OutputLengthContinuationState::Active(continuation) => {
            continuation.plan.agent_prompt_id.clone()
        }
        other => panic!("expected active output-length successor, got {other:?}"),
    };
    let agent = &h.agent_runtime.agent_registry.agents[&source_cid];
    assert!(matches!(
        &agent.turn.turn_state,
        AgentTurnState::AgentThinking { agent_prompt_id }
            if agent_prompt_id == &successor_id
    ));
    assert_eq!(agent.dispatch.in_flight_prompt, None);
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .agents
            .contains_key(&successor_id)
    );
    assert!(
        !h.provider_runtime
            .pending_prompts
            .contains_key(&successor_id)
    );
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: None,
        },
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .dispatch
            .pending_cancel
            .as_ref()
            .and_then(|pending| pending.agent_prompt_id.as_ref()),
        Some(&successor_id)
    );
    h.handle_extension_event(
        "length-created-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release cancellation-owned terminal");

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("durable events");
    let reserved_successor_id = records
        .iter()
        .find_map(|record| match &record.event {
            Event::ProviderResponseFinished(response) => {
                match &response.output_length_disposition {
                    tau_proto::OutputLengthDisposition::ContinuationPlanned {
                        successor_agent_prompt_id,
                        ..
                    } => Some(successor_agent_prompt_id.clone()),
                    _ => None,
                }
            }
            _ => None,
        })
        .expect("reserved successor");
    assert_eq!(reserved_successor_id, successor_id);
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentPromptStarted(started)
                    if started.agent_prompt_id == reserved_successor_id
            ))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == reserved_successor_id
                        && matches!(
                            response.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                                outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                                ..
                            }
                        )
            ))
            .count(),
        1
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .all(|agent| agent.dispatch.pending_cancel.is_none())
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .turn
            .turn_state,
        AgentTurnState::Idle
    ));
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&source_cid)
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id
                        == tau_proto::AgentOuterTurnId::for_prompt(&source.agent_prompt_id)
            ))
            .count(),
        1
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Unknown
    );
    h.shutdown().expect("shutdown");
}

fn park_output_length_failure_start(
    h: &mut Harness,
    source: &AgentPromptCreated,
    source_cid: &AgentId,
) -> tau_proto::AgentPromptId {
    h.handle_extension_event(
        "length-failure-race",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register prompt-start interceptor");
    h.handle_provider_response_finished(reasoning_only_length_response(source, 5))
        .expect("source response");
    h.provider_runtime.model_routes.remove(&source.model);
    h.handle_extension_event(
        "length-failure-race",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release normal prompt-start after route loss");
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "synthetic failure prompt-start is parked"
    );
    let successor_id = match &h.agent_runtime.agent_registry.agents[source_cid]
        .turn
        .output_length_continuation
    {
        OutputLengthContinuationState::Active(continuation) => {
            continuation.plan.agent_prompt_id.clone()
        }
        other => panic!("expected active output-length successor, got {other:?}"),
    };
    let agent = &h.agent_runtime.agent_registry.agents[source_cid];
    assert!(matches!(
        &agent.turn.turn_state,
        AgentTurnState::AgentThinking { agent_prompt_id }
            if agent_prompt_id == &successor_id
    ));
    assert_eq!(agent.dispatch.in_flight_prompt, None);
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .agents
            .contains_key(&successor_id)
    );
    assert!(
        !h.provider_runtime
            .pending_prompts
            .contains_key(&successor_id)
    );
    successor_id
}

/// Navigation queued behind a rejected synthetic start must retire that
/// attempt and finish on the original branch, even with cancellation pending.
#[test]
fn output_length_pre_delivery_failure_yields_to_dormant_repair() {
    for cancel in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path()).expect("start");
        let (ui, _socket) = connect_socket_ui(&mut h);
        h.submit_user_prompt(test_session_id("s1"), "route loss".to_owned())
            .expect("submit");
        let source = read_nth_prompt_created(&h, 0);
        let cid = h.agent_runtime.agent_registry.agent_routes[source.agent_id.as_str()].clone();
        let _interceptor = connect_test_tool(&mut h, "length-failure-race");
        let successor = park_output_length_failure_start(&mut h, &source, &cid);
        let steer = h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .head
            .expect("steer");
        if cancel {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: h.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(source.agent_id.clone()),
                    agent_prompt_id: None,
                },
            );
            assert!(
                h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_cancel
                    .is_some()
            );
        }
        h.handle_ui_navigate_tree(
            &ui,
            tau_proto::UiNavigateTree {
                session_id: test_session_id("s1"),
                target_agent_id: Some(source.agent_id.clone()),
                target: tau_proto::UiTreeNavigationTarget::Root,
            },
        )
        .expect("queue root navigation");
        reject_next_semantic_admission(&h);
        h.handle_extension_event(
            "length-failure-race",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("reject synthetic start");
        h.drain_deferred_publishes();
        h.retry_pending_agent_publish_completion(&cid);
        h.drain_publish_idle_dispatches();
        let agent = &h.agent_runtime.agent_registry.agents[&cid];
        assert_eq!(agent.identity.head, None);
        let runtime = &h.prompt_coordination.prompt_runtime;
        assert!(!runtime.pending_publish_completions.contains_key(&cid));
        assert!(!runtime.local_route_failures.contains(&successor));
        assert!(agent.dispatch.pending_cancel.is_none());
        assert!(matches!(agent.turn.turn_state, AgentTurnState::Idle));
        assert!(!event_log_events(&h).iter().any(|event| matches!(
            event,
            Event::AgentPromptCreated(prompt) if prompt.agent_prompt_id == successor
        )));

        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(source.agent_id.as_str())
            .expect("events");
        let turn = tau_proto::AgentOuterTurnId::for_prompt(&source.agent_prompt_id);
        let mut terminals = records.iter().filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(response) if response.agent_prompt_id == successor => {
                Some((record.parent, response))
            }
            _ => None,
        });
        let (parent, response) = terminals.next().expect("dormant failure");
        assert!(terminals.next().is_none());
        assert_eq!(parent, tau_core::AgentEventParent::Under(steer));
        assert!(response.output_items.is_empty());
        assert!(matches!(
            response.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                outer_turn_finish_owed: true,
                ..
            }
        ));
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    Event::AgentOuterTurnFinished(finish) if finish.outer_turn_id == turn
                ))
                .count(),
            1
        );
        let replay = tau_core::AgentTree::try_from_events(source.agent_id.clone(), &records)
            .expect("cold replay");
        for tree in [
            h.session_runtime
                .agent_store
                .agent(source.agent_id.as_str())
                .expect("live"),
            &replay,
        ] {
            assert_eq!(tree.head(), None);
            assert!(tree.prompt_started(&successor).is_none());
            assert!(!tree.outer_turn_is_open(&turn));
        }
        h.shutdown().expect("shutdown");
    }
}

/// Cancellation while a synthetic pre-delivery prompt-start is parked must
/// choose Cancelled instead of racing a second Failed terminal.
#[test]
fn output_length_pre_delivery_failure_race_prefers_cancellation_once() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "cancel local failure".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    let provider_route = h
        .provider_runtime
        .model_routes
        .get(&source.model)
        .cloned()
        .expect("provider route");
    let source_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    h.report_agent_work_status(
        &source_cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "cancel-bound work".to_owned(),
        )
        .expect("working report"),
    )
    .expect("record working status");
    let _interceptor = connect_test_tool(&mut h, "length-failure-race");
    let successor_id = park_output_length_failure_start(&mut h, &source, &source_cid);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: None,
        },
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .dispatch
            .pending_cancel
            .as_ref()
            .and_then(|pending| pending.agent_prompt_id.as_ref()),
        Some(&successor_id)
    );
    h.handle_extension_event(
        "length-failure-race",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit synthetic prompt-start and arbitrate cancellation");

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("durable events");
    let terminals = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(response) => {
                match &response.output_length_disposition {
                    tau_proto::OutputLengthDisposition::ContinuationTerminal {
                        outcome, ..
                    } => Some(*outcome),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        terminals,
        vec![tau_proto::OutputLengthContinuationOutcome::Cancelled]
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .all(|agent| agent.dispatch.pending_cancel.is_none())
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .turn
            .turn_state,
        AgentTurnState::Idle
    ));
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&source_cid)
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id
                        == tau_proto::AgentOuterTurnId::for_prompt(&source.agent_prompt_id)
            ))
            .count(),
        1
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Unknown
    );
    h.provider_runtime
        .model_routes
        .insert(source.model.clone(), provider_route);
    h.handle_disconnect(&crate::test_connection_id("length-failure-race"));
    h.submit_user_prompt(
        test_session_id("s1"),
        "same agent remains live after cancellation".to_owned(),
    )
    .expect("submit post-cancel prompt");
    let post_cancel = read_nth_prompt_created(&h, 1);
    assert_ne!(post_cancel.agent_prompt_id, source.agent_prompt_id);
    h.shutdown().expect("shutdown");
}

/// Cancellation before a real successor terminal commits must preserve its
/// response-local accounting while replacing all semantic output and follow-up
/// authority with one Cancelled terminal.
#[test]
fn output_length_real_terminal_race_cancels_with_exact_accounting() {
    assert_output_length_terminal_cancelled(false);
    assert_output_length_terminal_cancelled(true);
}

fn assert_output_length_terminal_cancelled(challenged: bool) {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "cancel real terminal".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 3))
        .expect("source response");
    let successor = read_nth_prompt_created(&h, 1);
    let source_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    h.report_agent_work_status(
        &source_cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "status-gated completion".to_owned(),
        )
        .expect("working report"),
    )
    .expect("record working status");
    let interceptor = connect_test_tool(&mut h, "length-real-terminal-race");
    h.handle_extension_event(
        "length-real-terminal-race",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register terminal interceptor");
    let public_id = durable_agent_id_for_conversation(&h, &source_cid);
    let mut terminal = if challenged {
        provider_text_response(
            &successor.agent_prompt_id,
            successor.agent_id.clone(),
            "must not become visible",
        )
    } else {
        reasoning_only_length_response(&successor, 7)
    };
    terminal.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 19,
        prompt_cached_tokens: 2,
        response_received_tokens: 7,
        ..Default::default()
    });
    h.handle_provider_response_finished(terminal)
        .expect("park real successor terminal");
    assert!(
        matches!(intercepted_payload(&interceptor).0, Event::ProviderResponseFinished(response)
        if (response.final_status_disposition == tau_proto::FinalStatusDisposition::Challenged) == challenged)
    );
    assert!(
        h.runtime_io.publication.pending_intercept.is_some(),
        "real terminal is parked"
    );
    assert!(!matches!(
        h.agent_runtime
            .agent_watch
            .provider_status
            .get(public_id.as_str())
            .map(|status| &status.state),
        Some(tau_proto::AgentWatchProviderState::TerminalIncomplete { .. })
    ));
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: None,
        },
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .dispatch
            .pending_prompts
            .is_empty()
            && !h.agent_runtime.agent_registry.agents[&source_cid]
                .dispatch
                .pending_replay_activation,
        "cancellation must consume queued successor activations: {:?}",
        h.agent_runtime.agent_registry.agents[&source_cid]
            .dispatch
            .pending_prompts
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2,
        "cancellation cannot dispatch before terminal commit"
    );
    h.handle_extension_event(
        "length-real-terminal-race",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit cancellation-owned terminal");

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("durable events");
    let cancelled = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == successor.agent_prompt_id =>
            {
                Some(response)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cancelled.len(), 1);
    let cancelled = cancelled[0];
    assert!(cancelled.output_items.is_empty());
    assert_eq!(
        cancelled.final_status_disposition,
        tau_proto::FinalStatusDisposition::Accepted
    );
    assert!(matches!(
        cancelled.output_length_disposition,
        tau_proto::OutputLengthDisposition::ContinuationTerminal {
            outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
            outer_turn_finish_owed: true,
            ..
        }
    ));
    let usage = cancelled.usage.as_ref().expect("provider usage retained");
    assert_eq!(usage.prompt_sent_tokens, 19);
    assert_eq!(usage.prompt_cached_tokens, 2);
    assert_eq!(usage.response_received_tokens, 7);
    assert!(cancelled.estimated_api_cost_rates.is_some());
    assert!(cancelled.estimated_api_cost_increment.is_some());
    assert!(!matches!(
        h.agent_runtime
            .agent_watch
            .provider_status
            .get(public_id.as_str())
            .map(|status| &status.state),
        Some(tau_proto::AgentWatchProviderState::TerminalIncomplete { .. })
    ));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Unknown
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&source_cid]
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| !prompt.text.contains("status"))
    );
    assert!(!event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::AgentMessageReceived(message)
            if message.message.body().contains("must not become visible")
    )));
    let events = event_log_events(&h);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        2,
        "cancellation cannot dispatch a status challenge or third request: {:?}",
        events
            .iter()
            .filter_map(|event| match event {
                Event::AgentPromptCreated(prompt) =>
                    Some((prompt.agent_prompt_id.clone(), prompt.context.clone(),)),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentInferenceDispatchStarted(_)))
            .count(),
        2
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentPromptStarted(_)))
            .count(),
        2
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::AgentMessageReceived(message)
            if message.kind == tau_proto::AgentMessageKind::WatchResponse
    )));
    h.submit_user_prompt(test_session_id("s1"), "next prompt".to_owned())
        .expect("dispatch after cancellation");
    let next = read_nth_prompt_created(&h, 2);
    assert_ne!(next.agent_prompt_id, successor.agent_prompt_id);
    h.shutdown().expect("shutdown");
}

/// Cancellation must claim a successor terminal retained after append
/// rejection, then repair it as one Cancelled terminal with no stale
/// completion.
#[test]
fn output_length_append_rejected_terminal_cancellation_repairs_once() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start");
    h.submit_user_prompt(test_session_id("s1"), "cancel rejected terminal".to_owned())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 3))
        .expect("source response");
    let successor = read_nth_prompt_created(&h, 1);
    let _interceptor = connect_test_tool(&mut h, "length-rejected-terminal");
    h.handle_extension_event(
        "length-rejected-terminal",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register terminal interceptor");
    let source_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(source.agent_id.as_str())
        .cloned()
        .expect("source route");
    let public_id = durable_agent_id_for_conversation(&h, &source_cid);
    let terminal = reasoning_only_length_response(&successor, 5);
    h.handle_provider_response_finished(terminal)
        .expect("park terminal");

    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "length-rejected-terminal",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release terminal into append failure");
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .values()
            .any(|completion| completion.owns_output_length_terminal(&successor.agent_prompt_id))
    );
    assert!(!matches!(
        h.agent_runtime
            .agent_watch
            .provider_status
            .get(public_id.as_str())
            .map(|status| &status.state),
        Some(tau_proto::AgentWatchProviderState::TerminalIncomplete { .. })
    ));
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(source.agent_id.clone()),
            agent_prompt_id: None,
        },
    );

    h.retry_pending_agent_publications();
    assert!(
        h.runtime_io.publication.pending_intercept.is_none(),
        "approved exact retry is not intercepted a second time"
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(
                h.agent_runtime
                    .agent_registry
                    .agent_routes
                    .get(source.agent_id.as_str())
                    .expect("source route")
            )
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(source.agent_id.as_str())
        .expect("durable events");
    let cancelled = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == successor.agent_prompt_id
                    && response.output_items.is_empty()
                    && matches!(
                        response.output_length_disposition,
                        tau_proto::OutputLengthDisposition::ContinuationTerminal {
                            outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                            ..
                        }
                    ) =>
            {
                Some(response)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cancelled.len(), 1);
    assert!(!matches!(
        h.agent_runtime
            .agent_watch
            .provider_status
            .get(public_id.as_str())
            .map(|status| &status.state),
        Some(tau_proto::AgentWatchProviderState::TerminalIncomplete { .. })
    ));
    let tau_proto::OutputLengthDisposition::ContinuationTerminal { outer_turn_id, .. } =
        &cancelled[0].output_length_disposition
    else {
        unreachable!("filtered cancellation terminal");
    };
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentOuterTurnFinished(finished)
                    if finished.outer_turn_id == *outer_turn_id
                        && finished.disposition
                            == tau_proto::AgentOuterTurnDisposition::Settled
            ))
            .count(),
        1
    );
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .values()
            .all(|agent| agent.dispatch.pending_cancel.is_none())
    );
    h.shutdown().expect("shutdown");
}

/// Only the publication that first reserved an ID may dispatch it. Replacing
/// that publication with cancellation releases the uncommitted ID for reuse.
#[test]
fn frozen_tool_declaration_owns_id_until_commit_or_cancel() {
    for cancel in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        enable_test_role_tools(&mut h, &["self_info"]);
        let first = ensure_test_user_agent(&mut h);
        let second = h.create_durable_user_agent(
            h.session_runtime.current_session_id.clone(),
            &h.config.selected_role.clone(),
        );
        for cid in [&first, &second] {
            h.dispatch_prompt_for_agent(cid, PendingPrompt::user("identify".to_owned()))
                .expect("dispatch");
        }
        let a = read_nth_prompt_created(&h, 0);
        let b = read_nth_prompt_created(&h, 1);
        assert_ne!(a.agent_id, b.agent_id);
        let id = "frozen-call";
        let response =
            |prompt| provider_tool_response(prompt, id, "self_info", CborValue::Map(Vec::new()));
        let interceptor = "declaration-interceptor";
        connect_test_tool(&mut h, interceptor);
        h.handle_extension_event(
            interceptor,
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![
                    EventSelector::Exact(tau_proto::EventName::UI_PROMPT_DRAFT),
                    EventSelector::Exact(tau_proto::EventName::PROVIDER_RESPONSE_FINISHED),
                ],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept canonical declaration");
        let pass = |h: &mut Harness| {
            h.handle_extension_event(
                interceptor,
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(None),
                })),
            )
            .expect("pass declaration")
        };
        // Queue an extension request ahead of the provider declaration. When
        // routing that request, the only reservation is still in the FIFO.
        connect_ready_configured_extension(
            &mut h,
            "direct-requester",
            "direct-requester",
            tau_proto::ClientKind::Tool,
        );
        h.publish_event(None, draft_event("hold publications"));
        h.handle_extension_event(
            "direct-requester",
            TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                event: Box::new(Event::ToolRequest(tau_proto::ToolRequest {
                    call_id: id.into(),
                    tool_name: ToolName::new("read"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Map(Vec::new()),
                    agent_id: b.agent_id.clone(),
                    originator: tau_proto::PromptOriginator::User,
                })),
                persist: false,
            })),
        )
        .expect("queue direct request");
        h.handle_provider_response_finished(response(&a))
            .expect("prepare first declaration");
        pass(&mut h); // Draft passes; canonical declaration parks.
        assert!(h.known_tool_call_ids().contains(id));
        reject_next_semantic_admission(&h);
        pass(&mut h);
        assert!(event_log_events(&h).iter().any(|event| matches!(event, Event::HarnessNotice(notice) if notice.message.contains("already-known call_id `frozen-call`"))));
        let call_ref = h
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions[&first]
            .completion
            .frozen_tool_calls()
            .expect("retained dispatch")
            .calls[0]
            .call
            .call_ref
            .expect("frozen declaration");
        h.handle_provider_response_finished(response(&b))
            .expect("prepare competing declaration");
        if cancel {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: h.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(a.agent_id.clone()),
                    agent_prompt_id: None,
                },
            );
        }
        pass(&mut h);
        let records = |h: &Harness, prompt: &AgentPromptCreated| {
            h.session_runtime
                .agent_store
                .snapshot_agent_events_for_test(prompt.agent_id.as_str())
                .expect("agent records")
        };
        let repaired = records(&h, &b)
            .into_iter()
            .find_map(|r| match r.event {
                Event::ProviderToolError(error)
                    if error.message.contains("reused prior tool call_id") =>
                {
                    Some(error.call_id)
                }
                _ => None,
            })
            .expect("second owner receives its own rejected duplicate");
        assert_ne!(repaired.as_str(), id);
        h.retry_pending_agent_publish_completion(&first);
        let first_records = records(&h, &a);
        let terminal = first_records.iter().find(|r| matches!(&r.event, Event::ProviderResponseFinished(response) if response.agent_prompt_id == a.agent_prompt_id)).expect("first terminal admitted");
        if cancel {
            assert!(
                matches!(&terminal.event, Event::ProviderResponseFinished(response) if response.error.as_deref() == Some("cancelled"))
            );
            assert!(!h.known_tool_call_ids().contains(id));
        } else {
            assert_eq!(terminal.observation_id, call_ref.declaration);
            assert!(first_records.iter().any(|r| matches!(&r.event, Event::ProviderToolResult(result) if result.call_id.as_str() == id)));
        }
        h.shutdown().expect("shutdown");
    }
}

/// Plain terminals without status or compaction policy must retain their exact
/// completion through admission rejection. Initial and post-tool responses may
/// settle (or cancel) only after commit, and replay must not repeat either
/// fact. Delivered activity must converge with the cleared provider owner.
#[test]
fn ordinary_terminal_admission_rejection_retains_completion_until_commit() {
    for (post_tool, cancel) in [(false, false), (true, false), (false, true), (true, true)] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        enable_test_role_tools(&mut h, &["self_info"]);
        let live = connect_test_tool(&mut h, "retained-terminal-stats");
        h.complete_subscription(
            &crate::test_connection_id("retained-terminal-stats"),
            Vec::new(),
            vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_STATS_UPDATED,
            )],
        )
        .expect("subscribe to retained terminal stats");
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("ordinary terminal".to_owned()))
            .expect("dispatch");
        let initial = read_nth_prompt_created(&h, 0);
        let prompt = if post_tool {
            h.handle_provider_response_finished(provider_tool_response(
                &initial,
                "ordinary-terminal-tool",
                "self_info",
                CborValue::Map(Vec::new()),
            ))
            .expect("complete tool round");
            read_nth_prompt_created(&h, 1)
        } else {
            initial
        };
        let outer_turn_id = h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .outer_turn
            .owned_id()
            .expect("active outer turn")
            .clone();
        connect_test_tool(&mut h, "ordinary-terminal-interceptor");
        h.handle_extension_event(
            "ordinary-terminal-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept terminal");
        h.handle_provider_response_finished(provider_text_response(
            &prompt.agent_prompt_id,
            prompt.agent_id.clone(),
            "retained ordinary answer",
        ))
        .expect("park terminal");
        reject_next_semantic_admission(&h);
        h.handle_extension_event(
            "ordinary-terminal-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("reject canonical admission");
        let counts = |h: &Harness| {
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(prompt.agent_id.as_str())
                .expect("records");
            (
                records
                    .iter()
                    .filter(|record| {
                        matches!(
                            &record.event,
                            Event::ProviderResponseFinished(response)
                                if response.agent_prompt_id == prompt.agent_prompt_id
                        )
                    })
                    .count(),
                records
                    .iter()
                    .filter(|record| {
                        matches!(
                            &record.event,
                            Event::AgentOuterTurnFinished(finished)
                                if finished.outer_turn_id == outer_turn_id
                        )
                    })
                    .count(),
            )
        };
        assert_eq!(counts(&h), (0, 0));
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .get(&cid)
                .is_some_and(
                    |completion| completion.owns_provider_terminal(&prompt.agent_prompt_id)
                )
        );
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .outer_turn
                .owned_id(),
            Some(&outer_turn_id)
        );
        if cancel {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: h.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(prompt.agent_id.clone()),
                    agent_prompt_id: None,
                },
            );
        }
        h.retry_pending_agent_publish_completion(&cid);
        h.retry_pending_agent_publish_completion(&cid);
        assert_eq!(counts(&h), (1, 1));
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty()
        );
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_cancel
                .is_none()
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(prompt.agent_id.as_str())
            .expect("records");
        let response = records
            .iter()
            .find_map(|record| match &record.event {
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == prompt.agent_prompt_id =>
                {
                    Some(response)
                }
                _ => None,
            })
            .expect("committed response");
        assert_eq!(response.error.as_deref(), cancel.then_some("cancelled"));
        assert_eq!(response.output_items.is_empty(), cancel);
        let current = h.agent_stats_snapshot(&cid).expect("current stats");
        let delivered = live
            .lock()
            .expect("frames")
            .iter()
            .rev()
            .find_map(|routed| match peel_inner_event(&routed.frame) {
                Some(Event::AgentStatsUpdated(stats)) if stats.agent_id == prompt.agent_id => {
                    Some(stats.clone())
                }
                _ => None,
            })
            .expect("delivered stats");
        assert_eq!(current.turn_activity, tau_proto::AgentTurnActivity::Idle);
        assert_eq!(delivered.turn_activity, current.turn_activity);
        assert_eq!(delivered.runtime_state, current.runtime_state);
        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(td.path(), "s1");
        let resumed =
            echo_harness_with_start_reason("s1", td.path(), tau_proto::SessionStartReason::Resume)
                .expect("resume");
        assert_eq!(counts(&resumed), (1, 1));
    }
}

/// Cancellation must discard the retained tool execution plan as well as the
/// canonical output, both before interception releases and after admission
/// rejects. Otherwise the committed canceled terminal could still run tools.
#[test]
fn canceled_retained_tool_terminal_never_dispatches_calls() {
    for reject_before_cancel in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        enable_test_role_tools(&mut h, &["self_info"]);
        h.install_internal_tool_handlers(vec![Arc::new(
            super::super::dispatch::RejectingStatusTool,
        )]);
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("cancel tools".to_owned()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let outer_turn_id = h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .outer_turn
            .owned_id()
            .expect("outer turn")
            .clone();
        connect_test_tool(&mut h, "cancel-tools-interceptor");
        h.handle_extension_event(
            "cancel-tools-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept");
        let call_id = ToolCallId::from("must-not-execute");
        for phase in [
            tau_proto::AgentWorkStatusPhase::Blocked,
            tau_proto::AgentWorkStatusPhase::Working,
        ] {
            h.report_agent_work_status(
                &cid,
                crate::WorkStatusReport::new(phase, "Finishing".into()).expect("valid report"),
            )
            .expect("accept status report");
        }
        let mut response = provider_tool_response(
            &prompt,
            call_id.as_str(),
            "self_info",
            CborValue::Map(Vec::new()),
        );
        response.output_items.extend(
            provider_text_response(
                &prompt.agent_prompt_id,
                prompt.agent_id.clone(),
                "tau-status: done - Abandoned terminal",
            )
            .output_items,
        );
        h.handle_provider_response_finished(response)
            .expect("park tool terminal");
        let release = |h: &mut Harness| {
            h.handle_extension_event(
                "cancel-tools-interceptor",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(None),
                })),
            )
            .expect("release terminal");
        };
        if reject_before_cancel {
            reject_next_semantic_admission(&h);
            release(&mut h);
        }
        h.handle_cancel_prompt(
            crate::harness::harness_connection_id(),
            &tau_proto::UiCancelPrompt {
                session_id: h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(prompt.agent_id.clone()),
                agent_prompt_id: None,
            },
        );
        if reject_before_cancel {
            h.retry_pending_agent_publish_completion(&cid);
        } else {
            release(&mut h);
        }
        h.retry_pending_agent_publish_completion(&cid);
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .turn
                .work_status
                .phase(),
            tau_proto::AgentWorkStatusPhase::Unknown,
            "the committed cancellation invalidates Working despite the earlier settled report"
        );
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty()
        );
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_cancel
                .is_none()
        );
        assert!(
            !h.tool_routing
                .tool_runtime
                .pending_tools
                .contains_key(&call_id)
        );
        assert!(!h.tool_routing.tool_runtime.tool_turn.is_in_flight(&call_id));
        let assert_records = |h: &Harness| {
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(prompt.agent_id.as_str())
                .expect("records");
            let terminals = records
                .iter()
                .filter_map(|record| match &record.event {
                    Event::ProviderResponseFinished(response)
                        if response.agent_prompt_id == prompt.agent_prompt_id =>
                    {
                        Some(response)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(terminals.len(), 1);
            assert_eq!(terminals[0].error.as_deref(), Some("cancelled"));
            assert!(terminals[0].output_items.is_empty());
            assert!(terminals[0].accepted_trailer_text.is_empty());
            assert_eq!(
                records
                    .iter()
                    .filter(|record| matches!(
                        &record.event, Event::AgentOuterTurnFinished(finished)
                            if finished.outer_turn_id == outer_turn_id
                    ))
                    .count(),
                1
            );
            assert!(records.iter().all(|record| !matches!(
                &record.event,
                Event::ToolResult(_) | Event::ToolError(_) | Event::ToolStarted(_)
            )));
        };
        assert_records(&h);
        assert!(event_log_events(&h).iter().all(|event| !matches!(
            event,
            Event::ToolStarted(_) | Event::ToolResult(_) | Event::ToolError(_)
        )));
        h.shutdown().expect("shutdown");
        drop(h);
        wait_for_session_unlock(td.path(), "s1");
        let resumed =
            echo_harness_with_start_reason("s1", td.path(), tau_proto::SessionStartReason::Resume)
                .expect("resume");
        assert_records(&resumed);
    }
}

/// Cancellation accepted while an ordinary provider terminal is parked owns
/// the sole durable initial or post-tool terminal, outer finish, and protected
/// standalone start; it releases retained/runtime state only after commit and
/// cold replay preserves each fact exactly once.
#[test]
fn parked_provider_terminal_cancellation_arbitrates_once() {
    enum Candidate {
        Plain,
        Challenge,
        ChallengedSuccessor,
        Inline,
        LengthSource,
        Tools,
        ToolsWithStatus,
        Continue,
    }

    for (candidate, post_tool, cancel_before_pass) in [
        (Candidate::Plain, false, false),
        (Candidate::Plain, true, false),
        (Candidate::Challenge, false, true),
        (Candidate::Challenge, true, false),
        (Candidate::ChallengedSuccessor, false, true),
        (Candidate::Inline, false, true),
        (Candidate::LengthSource, false, true),
        (Candidate::LengthSource, true, false),
        (Candidate::Tools, false, true),
        (Candidate::ToolsWithStatus, true, false),
        (Candidate::Continue, false, false),
    ] {
        let challenged = matches!(
            candidate,
            Candidate::Challenge | Candidate::ChallengedSuccessor
        );
        let output_length = matches!(candidate, Candidate::ChallengedSuccessor);
        let inline = matches!(candidate, Candidate::Inline);
        let has_status = challenged || matches!(candidate, Candidate::ToolsWithStatus);
        let td = TempDir::new().expect("tempdir");
        let state = td
            .path()
            .join(if post_tool { "post-tool" } else { "initial" });
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_test_role_tools(&mut h, &["self_info"]);
        if has_status {
            h.install_internal_tool_handlers(vec![std::sync::Arc::new(
                super::super::dispatch::RejectingStatusTool,
            )]);
        }
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .supports_standalone_compaction = true;
        let cid = ensure_test_user_agent(&mut h);
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("selected role")
            .compactions
            .insert(
                "terminal-race".to_owned(),
                tau_config::settings::CompactionPolicy {
                    threshold: path_tau_config_settings::CompactionPolicyThreshold::Tokens(1),
                    enable: !inline,
                    when: tau_config::settings::ContextPolicyWhen {
                        idle: None,
                        at: path_tau_config_settings::ContextPolicyPoint::OuterTurnFinished,
                        statuses: Some(vec![if has_status {
                            tau_proto::AgentWorkStatusPhase::Unreported
                        } else {
                            tau_proto::AgentWorkStatusPhase::Done
                        }]),
                    },
                },
            );
        {
            let agent = h
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("agent");
            agent.execution.context_input_tokens = Some(tau_proto::TokenCount::new(100));
            agent.execution.context_usage_model = Some("test/model".into());
            agent.execution.context_usage_prompt_id =
                Some(test_agent_prompt_id("ap-terminal-race-usage"));
            agent.execution.context_usage_head = agent.identity.head;
        }
        h.dispatch_prompt_for_agent(
            &cid,
            PendingPrompt::user(format!("terminal race post_tool={post_tool}")),
        )
        .expect("dispatch initial prompt");
        let initial = read_nth_prompt_created(&h, 0);
        let terminal_prompt = if output_length {
            h.handle_provider_response_finished(reasoning_only_length_response(&initial, 3))
                .expect("length source");
            read_nth_prompt_created(&h, 1)
        } else if post_tool {
            h.handle_provider_response_finished(provider_tool_response(
                &initial,
                "terminal-race-tool",
                "self_info",
                CborValue::Map(Vec::new()),
            ))
            .expect("complete tool-call response");
            read_nth_prompt_created(&h, 1)
        } else {
            initial
        };
        let parent = h
            .selected_head_for_agent(&cid)
            .unwrap_or(tau_proto::AgentHead::Root);
        let interceptor = if post_tool {
            "post-tool-terminal-race"
        } else {
            "initial-terminal-race"
        };
        let frames = connect_test_tool(&mut h, interceptor);
        h.handle_extension_event(
            interceptor,
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register terminal interceptor");
        let mut response = provider_text_response(
            &terminal_prompt.agent_prompt_id,
            terminal_prompt.agent_id.clone(),
            if has_status {
                "candidate\ntau-status: working - Checking"
            } else {
                "provider won before durable admission"
            },
        );
        match candidate {
            Candidate::LengthSource => {
                response = reasoning_only_length_response(&terminal_prompt, 3)
            }
            Candidate::Tools | Candidate::ToolsWithStatus => {
                let mut spec = staged_tool_spec("abandoned_tool");
                spec.tags
                    .push(tau_proto::ToolTag::new(tau_proto::TOOL_OUTPUT_STREAM_TAG));
                h.prompt_coordination
                    .prompt_runtime
                    .tool_specs
                    .insert(terminal_prompt.agent_prompt_id.clone(), vec![spec]);
                let mut tools = provider_tool_response(
                    &terminal_prompt,
                    "abandoned",
                    "abandoned_tool",
                    CborValue::Map(Vec::new()),
                );
                if matches!(candidate, Candidate::ToolsWithStatus) {
                    tools.output_items.extend(response.output_items);
                }
                response = tools;
            }
            Candidate::Continue => response.stop_reason = tau_proto::ProviderStopReason::Continue,
            _ => {}
        }
        response.usage = Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 250,
            response_received_tokens: 1,
            ..Default::default()
        });
        if inline {
            response.output_items = vec![tau_proto::ContextItem::Compaction(
                tau_proto::OpaqueProviderItem::from_raw_json(r#"{"type":"compaction"}"#)
                    .expect("valid compaction item"),
            )];
        }
        h.handle_provider_response_finished(response)
            .expect("park provider terminal");
        let Event::ProviderResponseFinished(parked) = intercepted_payload(&frames).0 else {
            panic!("expected provider terminal");
        };
        if has_status {
            assert!(!parked.accepted_trailer_text.is_empty());
        }
        if challenged {
            assert_eq!(
                parked.final_status_disposition,
                tau_proto::FinalStatusDisposition::Challenged
            );
        }
        if !matches!(candidate, Candidate::Plain) {
            assert!(parked.automatic_compaction_decision.is_none());
        }
        if matches!(candidate, Candidate::LengthSource) {
            assert!(matches!(
                parked.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
            ));
        }
        if matches!(candidate, Candidate::Tools | Candidate::ToolsWithStatus) {
            assert_eq!(parked.streamed_tool_items, vec![0]);
        }
        let cancel = |h: &mut Harness| {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: h.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(terminal_prompt.agent_id.clone()),
                    agent_prompt_id: matches!(candidate, Candidate::LengthSource)
                        .then(|| terminal_prompt.agent_prompt_id.clone()),
                },
            );
            assert!(
                h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_cancel
                    .is_some(),
                "post_tool={post_tool}"
            );
        };

        if cancel_before_pass {
            cancel(&mut h);
        }
        reject_next_semantic_admission(&h);
        h.handle_extension_event(
            interceptor,
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("retain append-rejected provider terminal");
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .get(&cid)
                .is_some_and(|completion| {
                    completion.owns_provider_terminal(&terminal_prompt.agent_prompt_id)
                }),
            "post_tool={post_tool}"
        );
        if !cancel_before_pass {
            cancel(&mut h);
        }
        h.retry_pending_agent_publish_completion(&cid);
        assert!(
            h.runtime_io.publication.pending_intercept.is_none(),
            "approved retry bypasses interception post_tool={post_tool}"
        );

        let terminals = |h: &Harness| {
            h.session_runtime
                .agent_store
                .snapshot_agent_events_for_test(terminal_prompt.agent_id.as_str())
                .expect("durable agent events")
                .into_iter()
                .filter(|record| match &record.event {
                    Event::ProviderResponseFinished(response) => {
                        response.agent_prompt_id == terminal_prompt.agent_prompt_id
                    }
                    Event::AgentPromptTerminated(terminated) => {
                        terminated.agent_prompt_id == terminal_prompt.agent_prompt_id
                    }
                    _ => false,
                })
                .collect::<Vec<_>>()
        };
        let live = terminals(&h);
        assert_eq!(
            live.len(),
            1,
            "post_tool={post_tool}, retained={}, pending_cancel={}, events={:?}",
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(&cid),
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_cancel
                .is_some(),
            event_log_events(&h)
        );
        assert_eq!(
            live[0].parent,
            tau_core::AgentEventParent::from_head(parent),
            "post_tool={post_tool}"
        );
        assert!(matches!(
            &live[0].event,
            Event::ProviderResponseFinished(response)
                if response.stop_reason == tau_proto::ProviderStopReason::Error
                    && response.error.as_deref() == Some("cancelled")
                    && response.output_items.is_empty()
        ));
        let Event::ProviderResponseFinished(response) = &live[0].event else {
            unreachable!("filtered cancellation terminal");
        };
        assert_eq!(
            response.final_status_disposition,
            tau_proto::FinalStatusDisposition::Accepted
        );
        assert!(response.accepted_trailer_text.is_empty());
        assert!(response.streamed_tool_items.is_empty());
        assert_eq!(
            response
                .usage
                .as_ref()
                .expect("retained accounting")
                .prompt_sent_tokens,
            250
        );
        let agent = &h.agent_runtime.agent_registry.agents[&cid];
        assert!(agent.dispatch.pending_prompts.is_empty());
        if challenged {
            assert_eq!(
                agent.turn.work_status.phase(),
                tau_proto::AgentWorkStatusPhase::Unreported
            );
        }
        if output_length {
            assert!(matches!(
                response.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationTerminal {
                    outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                    outer_turn_finish_owed: true,
                    ..
                }
            ));
        }
        if !output_length {
            assert_eq!(
                response.output_length_disposition,
                tau_proto::OutputLengthDisposition::None
            );
        }
        if matches!(candidate, Candidate::LengthSource) {
            assert!(
                agent
                    .turn
                    .output_length_continuation
                    .outer_turn_id()
                    .is_none()
            );
            assert!(
                event_log_events(&h)
                    .iter()
                    .all(|event| !matches!(event, Event::AgentPromptSteered(_)))
            );
        }
        if inline {
            assert!(response.automatic_compaction_decision.is_none());
            assert_eq!(
                agent.execution.context_input_tokens,
                Some(tau_proto::TokenCount::new(250))
            );
            assert_eq!(
                agent.execution.context_usage_model,
                Some("test/model".into())
            );
            assert!(agent.dispatch.catalog.is_some());
            h.shutdown().expect("shutdown");
            continue;
        }
        let decision = response
            .automatic_compaction_decision
            .as_ref()
            .expect("exact provider observation retains automatic decision");
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(terminal_prompt.agent_id.as_str())
            .expect("durable records");
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    Event::AgentOuterTurnFinished(finished)
                        if finished.outer_turn_id == decision.outer_turn_id && finished.automatic_compaction_decision.as_ref() == Some(&decision.transaction_id)
                ))
                .count(),
            1,
            "post_tool={post_tool}"
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    Event::AgentStandaloneCompactionStarted(started)
                        if started.transaction_id == decision.transaction_id
                ))
                .count(),
            1,
            "post_tool={post_tool}"
        );
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty()
                && h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_cancel
                    .is_none(),
            "post_tool={post_tool}"
        );
        drop(h);
        wait_for_session_unlock(&state, "s1");
        if challenged || cancel_before_pass {
            // Crash before either finish-repair path has run. In particular,
            // output length and automatic policy must not each close the turn.
            let cut = records.iter().position(|record| matches!(
                &record.event, Event::ProviderResponseFinished(response) if response.agent_prompt_id == terminal_prompt.agent_prompt_id
            )).expect("terminal");
            rewrite_agent_records(&state, &terminal_prompt.agent_id, &records[..=cut]);
        }
        let resumed =
            echo_harness_with_start_reason("s1", &state, tau_proto::SessionStartReason::Resume)
                .expect("resume");
        assert_eq!(terminals(&resumed).len(), 1, "post_tool={post_tool}");
        let resumed_records = resumed
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(terminal_prompt.agent_id.as_str())
            .expect("resumed durable records");
        assert_eq!(
            resumed_records
                .iter()
                .filter(|r| matches!(r.event, Event::AgentOuterTurnFinished(_)))
                .count(),
            1
        );
        assert_eq!(
            resumed_records
                .iter()
                .filter(|r| matches!(&r.event, Event::AgentInferenceDispatchStarted(_)))
                .count(),
            1 + usize::from(output_length || post_tool)
        );
        assert_eq!(
            resumed_records
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    Event::AgentOuterTurnFinished(finished)
                        if finished.outer_turn_id == decision.outer_turn_id && finished.automatic_compaction_decision.as_ref() == Some(&decision.transaction_id)
                ))
                .count(),
            1,
            "post_tool={post_tool}"
        );
        assert_eq!(
            resumed_records
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    Event::AgentStandaloneCompactionStarted(started)
                        if started.transaction_id == decision.transaction_id
                ))
                .count(),
            1,
            "post_tool={post_tool}"
        );
    }
}

/// An earlier same-agent gated terminal cannot consume a cancellation owned by
/// a later prompt; only the exact later response is rewritten and clears its
/// retained completion after durable admission.
#[test]
fn earlier_gated_terminal_cannot_claim_later_prompt_cancellation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let earlier_prompt_id = test_agent_prompt_id("ap-earlier-gated-terminal");
    let later_prompt_id = test_agent_prompt_id("ap-later-cancelled-terminal");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .pending_cancel = Some(crate::agent::PendingCancel {
        requester_client_id: crate::harness::harness_connection_id().clone(),
        agent_prompt_id: Some(later_prompt_id.clone()),
        reason: "cancelled by user".to_owned(),
    });
    let session_generation = h.session_runtime.current_session_generation;
    let make = |prompt_id: &tau_proto::AgentPromptId| {
        let response = provider_text_response(prompt_id, agent_id.clone(), "candidate");
        let completion = AgentPublishCompletion::GatedFinal {
            response_trailers: Vec::new(),
            trailer_admission: None,
            cancellation: None,
            batch_parent: tau_proto::AgentHead::Root,
            disposition: GatedFinalDisposition::Accept {
                terminal: Box::new(CommittedGatedFinal {
                    response: response.clone(),
                    input_tokens: None,
                    context_size_alerts: Default::default(),
                    is_non_tool_ext_query: false,
                    source: None,
                    tool_effect: CommittedOutputLengthToolEffect::None,
                    reducer: CommittedGatedFinalReducer::Shared,
                }),
            },
        };
        let sync = ConversationHeadSync {
            tool_runtime_reminder: None,
            user_response_baseline: None,
            cid: cid.clone(),
            agent_id: Some(agent_id.clone()),
            session_generation,
            fold_parent: None,
            suppress_activation_dispatch: true,
            continuation: Some(PostCommitContinuation::AgentPublish(Box::new(completion))),
            notify_watchers: false,
        };
        (Event::ProviderResponseFinished(response), Some(sync))
    };

    let (mut earlier, mut earlier_sync) = make(&earlier_prompt_id);
    if let Event::ProviderResponseFinished(response) = &mut earlier {
        response.stop_reason = tau_proto::ProviderStopReason::Error;
        response.error = Some("cancelled".to_owned());
        response.output_items.clear();
    }
    h.arbitrate_prompt_terminal_cancellation(&mut earlier, &mut earlier_sync);
    assert!(matches!(
        earlier,
        Event::ProviderResponseFinished(response)
            if response.agent_prompt_id == earlier_prompt_id
                && response.error.as_deref() == Some("cancelled")
    ));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_some()
    );
    let earlier_completion = match earlier_sync
        .take()
        .and_then(|sync| sync.continuation)
        .expect("earlier completion")
    {
        PostCommitContinuation::AgentPublish(completion) => *completion,
        _ => panic!("expected agent completion"),
    };
    h.report_agent_work_status(
        &cid,
        crate::WorkStatusReport::new(
            tau_proto::AgentWorkStatusPhase::Working,
            "later prompt still working".to_owned(),
        )
        .expect("working report"),
    )
    .expect("record later working status");
    let through = h
        .selected_head_for_agent(&cid)
        .unwrap_or(tau_proto::AgentHead::Root);
    h.complete_agent_publish(&cid, earlier_completion, through);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .as_ref()
            .is_some_and(|pending| pending.agent_prompt_id.as_ref() == Some(&later_prompt_id)),
        "earlier post-commit completion cannot consume later cancellation"
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Working,
        "earlier completion cannot invalidate later Working status"
    );
    let (mut later, mut later_sync) = make(&later_prompt_id);
    h.arbitrate_prompt_terminal_cancellation(&mut later, &mut later_sync);
    assert!(matches!(
        later,
        Event::ProviderResponseFinished(response)
            if response.agent_prompt_id == later_prompt_id
                && response.error.as_deref() == Some("cancelled")
                && response.output_items.is_empty()
    ));
    let later_completion = match later_sync
        .take()
        .and_then(|sync| sync.continuation)
        .expect("later completion")
    {
        PostCommitContinuation::AgentPublish(completion) => *completion,
        _ => panic!("expected agent completion"),
    };
    let through = h
        .selected_head_for_agent(&cid)
        .unwrap_or(tau_proto::AgentHead::Root);
    h.complete_agent_publish(&cid, later_completion, through);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_none(),
        "exact later post-commit completion clears cancellation"
    );
}

/// Replay eligibility rejects side conversations and adapter/representation
/// mismatches even when a neighboring reasoning shape looks replayable.
#[test]
fn reasoning_only_length_rejects_other_adapters_and_side_conversations() {
    let cases = [
        (
            tau_proto::ProviderBackendKind::Responses,
            tau_proto::PromptOriginator::User,
        ),
        (
            tau_proto::ProviderBackendKind::ChatCompletions,
            tau_proto::PromptOriginator::Extension {
                name: crate::test_extension_name("side-agent-owner"),
                query_id: "side-query".to_owned(),
            },
        ),
    ];
    for (index, (backend_kind, originator)) in cases.into_iter().enumerate() {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path()).expect("start");
        h.submit_user_prompt(test_session_id("s1"), format!("eligibility case {index}"))
            .expect("submit");
        let source = read_nth_prompt_created(&h, 0);
        if !originator.is_user() {
            let cid = h
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(source.agent_id.as_str())
                .cloned()
                .expect("source route");
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("source agent")
                .identity
                .originator = originator.clone();
        }
        h.handle_provider_response_finished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: source.agent_prompt_id.clone(),
            agent_id: source.agent_id.clone(),
            output_items: vec![ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                kind: tau_proto::ReasoningTextKind::Full,
                text: "retained reasoning".to_owned(),
            })],
            stop_reason: tau_proto::ProviderStopReason::Length,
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
            originator,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: Some(tau_proto::ProviderBackend {
                kind: backend_kind,
                base_url: "https://example.invalid/v1".to_owned(),
                transport: tau_proto::ProviderBackendTransport::HttpSse,
                stale_chain_fallback: false,
            }),
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
        .expect("length terminal accepted");

        assert!(
            h.session_runtime
                .agent_store
                .snapshot_agent_events_for_test(source.agent_id.as_str())
                .expect("durable events")
                .iter()
                .filter_map(|record| match &record.event {
                    Event::ProviderResponseFinished(response) => Some(response),
                    _ => None,
                })
                .all(|response| response.output_length_disposition
                    == tau_proto::OutputLengthDisposition::None),
            "case {index} must not reserve a successor"
        );
        h.shutdown().expect("shutdown");
    }
}

/// Eligibility for the one replay-safe continuation is exact: ordinary user
/// inference needs either Chat Completions Full reasoning or public Responses
/// opaque reasoning, with no assistant message or tool call. Every other
/// Length remains a visible semantic failure without reserving or dispatching
/// anything, and no non-Inference operation becomes replay authority.
///
/// The fixture stays memory-only because this matrix covers eligibility and
/// reconstructs every row through `AgentTree`; dedicated crash-cut and restart
/// tests cover asynchronous persistence durability.
#[test]
fn output_length_eligibility_matrix_is_exact() {
    use std::time::Instant;

    // Write directly so nextest retains the last marker when it kills libtest
    // before libtest can flush its own captured output.
    macro_rules! progress {
        ($($arg:tt)*) => {{
            use std::io::Write as _;
            writeln!(std::io::stderr().lock(), $($arg)*)
                .expect("write output-length eligibility diagnostic");
        }};
    }

    struct Case {
        name: &'static str,
        output_items: Vec<ContextItem>,
        stop_reason: tau_proto::ProviderStopReason,
        error: Option<String>,
        failure_kind: Option<tau_proto::ProviderFailureKind>,
        backend: Option<tau_proto::ProviderBackend>,
        originator: tau_proto::PromptOriginator,
        operation: Option<tau_proto::PromptOperation>,
        expect_plan: bool,
    }
    let chat = || tau_proto::ProviderBackend {
        kind: tau_proto::ProviderBackendKind::ChatCompletions,
        base_url: "https://example.invalid/v1".to_owned(),
        transport: tau_proto::ProviderBackendTransport::HttpSse,
        stale_chain_fallback: false,
    };
    let responses = || tau_proto::ProviderBackend {
        kind: tau_proto::ProviderBackendKind::PublicResponses,
        base_url: "https://example.invalid/v1".to_owned(),
        transport: tau_proto::ProviderBackendTransport::HttpSse,
        stale_chain_fallback: false,
    };
    let full_reasoning = ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Full,
        text: "retained reasoning".to_owned(),
    });
    let call = ContextItem::ToolCall(ToolCallItem {
        call_id: "eligibility-call".into(),
        name: ToolName::new("eligibility_tool"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(Vec::new()),
        raw_arguments_json: None,
        responses_envelope: None,
    });
    let cases = [
        Case {
            name: "full reasoning",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: true,
        },
        Case {
            name: "summary-only reasoning",
            output_items: vec![ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                kind: tau_proto::ReasoningTextKind::Summary,
                text: "summary".to_owned(),
            })],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "empty full reasoning",
            output_items: vec![ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                kind: tau_proto::ReasoningTextKind::Full,
                text: String::new(),
            })],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "mixed full reasoning and assistant message",
            output_items: vec![
                full_reasoning.clone(),
                ContextItem::Message(MessageItem {
                    provider_content: Vec::new(),
                    role: tau_proto::ContextRole::Assistant,
                    content: vec![tau_proto::ContentPart::Text {
                        text: "partial prose".to_owned(),
                    }],
                    phase: None,
                    responses_raw_json: None,
                }),
            ],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "full reasoning with tool call",
            output_items: vec![full_reasoning.clone(), call.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "length with an unfinished tool diagnostic",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: Some("Model reached its output-token limit while producing a tool call.".to_owned()),
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "provider error",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Error,
            error: Some("boom".to_owned()),
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "failure kind",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Error,
            error: None,
            failure_kind: Some(tau_proto::ProviderFailureKind::RequestRejected),
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "end turn stop",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::EndTurn,
            error: None,
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "missing backend",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: None,
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "responses backend with mismatched full text reasoning",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(responses()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "responses plain reasoning",
            output_items: vec![
                ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                    kind: tau_proto::ReasoningTextKind::Full,
                    text: "retained reasoning".to_owned(),
                }),
                ContextItem::Reasoning(
                    tau_proto::OpaqueProviderItem::from_raw_json(
                        r#"{"type":"reasoning","id":"rs_eligible","summary":[],"content":[{"type":"reasoning_text","text":"retained reasoning"}]}"#,
                    )
                    .expect("valid plain reasoning"),
                ),
            ],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(responses()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: true,
        },
        Case {
            name: "public responses reasoning with prose",
            output_items: vec![
                ContextItem::Reasoning(
                    tau_proto::OpaqueProviderItem::from_raw_json(
                        r#"{"type":"reasoning","id":"rs_mixed","summary":[],"content":[{"type":"reasoning_text","text":"retained reasoning"}]}"#,
                    )
                    .expect("valid opaque reasoning"),
                ),
                ContextItem::Message(MessageItem {
                    provider_content: Vec::new(),
                    role: tau_proto::ContextRole::Assistant,
                    content: vec![tau_proto::ContentPart::Text {
                        text: "partial prose".to_owned(),
                    }],
                    phase: None,
                    responses_raw_json: None,
                }),
            ],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(responses()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "public responses encrypted reasoning",
            output_items: vec![ContextItem::Reasoning(
                tau_proto::OpaqueProviderItem::from_raw_json(
                    r#"{"type":"reasoning","id":"rs_encrypted","encrypted_content":"opaque","content":[]}"#,
                )
                .expect("valid opaque item"),
            )],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(responses()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "public responses summary-only reasoning",
            output_items: vec![ContextItem::Reasoning(
                tau_proto::OpaqueProviderItem::from_raw_json(
                    r#"{"type":"reasoning","id":"rs_summary","summary":[{"type":"summary_text","text":"summary"}],"content":[]}"#,
                )
                .expect("valid opaque item"),
            )],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(responses()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "public responses reasoning with unknown provider item",
            output_items: vec![
                ContextItem::Reasoning(
                    tau_proto::OpaqueProviderItem::from_raw_json(
                        r#"{"type":"reasoning","id":"rs_unknown_peer","summary":[],"content":[{"type":"reasoning_text","text":"retained reasoning"}]}"#,
                    )
                    .expect("valid plain reasoning"),
                ),
                ContextItem::UnknownProviderItem(
                    tau_proto::OpaqueProviderItem::from_raw_json(
                        r#"{"type":"future_output","value":"not reasoning"}"#,
                    )
                    .expect("valid unknown item"),
                ),
            ],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(responses()),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "private responses opaque reasoning",
            output_items: vec![ContextItem::Reasoning(
                tau_proto::OpaqueProviderItem::from_raw_json(
                    r#"{"type":"reasoning","id":"rs_private","encrypted_content":"opaque"}"#,
                )
                .expect("valid opaque reasoning"),
            )],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(tau_proto::ProviderBackend {
                kind: tau_proto::ProviderBackendKind::Responses,
                base_url: "https://chatgpt.com/backend-api".to_owned(),
                transport: tau_proto::ProviderBackendTransport::Websocket,
                stale_chain_fallback: false,
            }),
            originator: tau_proto::PromptOriginator::User,
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "side conversation",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::Extension {
                name: crate::test_extension_name("side-agent-eligibility"),
                query_id: "side-eligibility".to_owned(),
            },
            operation: None,
            expect_plan: false,
        },
        Case {
            name: "standalone compaction",
            output_items: vec![full_reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            failure_kind: None,
            backend: Some(chat()),
            originator: tau_proto::PromptOriginator::User,
            operation: Some(tau_proto::PromptOperation::StandaloneCompaction),
            expect_plan: false,
        },
    ];
    let test_started = Instant::now();
    for (index, case) in cases.into_iter().enumerate() {
        let row_started = Instant::now();
        progress!(
            "output-length eligibility row {index}: enter at {:?}",
            test_started.elapsed()
        );

        let stage_started = Instant::now();
        progress!("output-length eligibility row {index}: fixture enter");
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness_memory_only(td.path()).expect("start");
        progress!(
            "output-length eligibility row {index}: fixture exit after {:?}",
            stage_started.elapsed()
        );

        let stage_started = Instant::now();
        progress!("output-length eligibility row {index}: setup enter");
        // Register the eligibility tool so any erroneous dispatch would be
        // observable in the frames and pending-tool state.
        connect_test_tool(&mut h, "eligibility-tool");
        h.tool_routing.registry.register(
            &crate::test_connection_id("eligibility-tool"),
            staged_tool_spec("eligibility_tool"),
        );
        h.submit_user_prompt(test_session_id("s1"), format!("eligibility row {index}"))
            .expect("submit");
        let source = read_nth_prompt_created(&h, 0);
        progress!(
            "output-length eligibility row {index}: setup exit after {:?}",
            stage_started.elapsed()
        );

        let stage_started = Instant::now();
        progress!("output-length eligibility row {index}: terminal enter");
        if let Some(operation) = case.operation {
            h.prompt_coordination
                .prompt_runtime
                .operations
                .insert(source.agent_prompt_id.clone(), (operation, false));
        }
        if !case.originator.is_user() {
            let cid = h
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(source.agent_id.as_str())
                .cloned()
                .expect("source route");
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("source agent")
                .identity
                .originator = case.originator.clone();
        }
        h.handle_provider_response_finished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: source.agent_prompt_id.clone(),
            agent_id: source.agent_id.clone(),
            output_items: case.output_items,
            stop_reason: case.stop_reason,
            error: case.error,
            failure_kind: case.failure_kind,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            usage: None,
            originator: case.originator,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: case.backend,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
        .expect("length terminal accepted");
        progress!(
            "output-length eligibility row {index}: terminal exit after {:?}",
            stage_started.elapsed()
        );

        let stage_started = Instant::now();
        progress!("output-length eligibility row {index}: assertions enter");
        let planned = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(source.agent_id.as_str())
            .expect("agent events")
            .iter()
            .filter(|record| {
                matches!(
                    &record.event,
                    Event::ProviderResponseFinished(response)
                        if matches!(
                            response.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
                        )
                )
            })
            .count();
        let created = event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count();
        assert_eq!(
            planned,
            usize::from(case.expect_plan),
            "row {index} ({}) plan count",
            case.name
        );
        assert_eq!(
            created,
            if case.expect_plan { 2 } else { 1 },
            "row {index} ({}) successor prompt",
            case.name
        );
        assert!(
            h.tool_routing.tool_runtime.tool_turn.is_empty(),
            "row {index} ({}) must never dispatch a call",
            case.name
        );
        assert!(
            !h.tool_routing
                .tool_runtime
                .pending_tools
                .contains_key("eligibility-call"),
            "row {index} ({}) must not register a pending call",
            case.name
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(source.agent_id.as_str())
            .expect("agent events")
            .to_vec();
        tau_core::AgentTree::try_from_events(source.agent_id.clone(), &records)
            .unwrap_or_else(|error| panic!("row {index} ({}) cold replay: {error}", case.name));
        progress!(
            "output-length eligibility row {index}: assertions exit after {:?}",
            stage_started.elapsed()
        );

        let stage_started = Instant::now();
        progress!("output-length eligibility row {index}: shutdown enter");
        h.shutdown().expect("shutdown");
        progress!(
            "output-length eligibility row {index}: shutdown exit after {:?}",
            stage_started.elapsed()
        );

        let stage_started = Instant::now();
        progress!("output-length eligibility row {index}: drop enter");
        drop(h);
        drop(td);
        progress!(
            "output-length eligibility row {index}: drop exit after {:?}; row exit after {:?}",
            stage_started.elapsed(),
            row_started.elapsed()
        );
    }
}

/// The reserved successor terminal matrix is exact: normal answers and real
/// tool calls complete while the finish bit follows the actual post-suppression
/// tool continuation, and length, errors, and repetition stay visibly
/// incomplete or failed without executing calls.
#[test]
fn output_length_successor_terminal_matrix_is_exact() {
    struct Case {
        name: &'static str,
        output_items: Vec<ContextItem>,
        stop_reason: tau_proto::ProviderStopReason,
        error: Option<String>,
        expected_outcome: tau_proto::OutputLengthContinuationOutcome,
        expected_finish_owed: bool,
        expects_dispatch: bool,
    }
    let call = ContextItem::ToolCall(ToolCallItem {
        call_id: "successor-call".into(),
        name: ToolName::new("successor_tool"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(Vec::new()),
        raw_arguments_json: None,
        responses_envelope: None,
    });
    let reasoning = ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Full,
        text: "successor reasoning".to_owned(),
    });
    let assistant_message = ContextItem::Message(MessageItem {
        provider_content: Vec::new(),
        role: tau_proto::ContextRole::Assistant,
        content: vec![tau_proto::ContentPart::Text {
            text: "finished".to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    });
    let cases = [
        Case {
            name: "end turn assistant",
            output_items: vec![assistant_message.clone()],
            stop_reason: tau_proto::ProviderStopReason::EndTurn,
            error: None,
            expected_outcome: tau_proto::OutputLengthContinuationOutcome::Completed,
            expected_finish_owed: true,
            expects_dispatch: false,
        },
        Case {
            name: "length",
            output_items: vec![reasoning.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            expected_outcome: tau_proto::OutputLengthContinuationOutcome::Incomplete,
            expected_finish_owed: true,
            expects_dispatch: false,
        },
        Case {
            name: "length with truncated call",
            output_items: vec![reasoning.clone(), call.clone()],
            stop_reason: tau_proto::ProviderStopReason::Length,
            error: None,
            expected_outcome: tau_proto::OutputLengthContinuationOutcome::Incomplete,
            expected_finish_owed: true,
            expects_dispatch: false,
        },
        Case {
            name: "provider error",
            output_items: Vec::new(),
            stop_reason: tau_proto::ProviderStopReason::Error,
            error: Some("boom".to_owned()),
            expected_outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
            expected_finish_owed: true,
            expects_dispatch: false,
        },
        Case {
            name: "repetition",
            output_items: Vec::new(),
            stop_reason: tau_proto::ProviderStopReason::RepetitionDetected,
            error: None,
            expected_outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
            expected_finish_owed: true,
            expects_dispatch: false,
        },
        Case {
            name: "tool calls",
            output_items: vec![call.clone()],
            stop_reason: tau_proto::ProviderStopReason::ToolCalls,
            error: None,
            expected_outcome: tau_proto::OutputLengthContinuationOutcome::Completed,
            expected_finish_owed: false,
            expects_dispatch: true,
        },
        Case {
            name: "tool calls with zero calls",
            output_items: Vec::new(),
            stop_reason: tau_proto::ProviderStopReason::ToolCalls,
            error: None,
            expected_outcome: tau_proto::OutputLengthContinuationOutcome::Completed,
            expected_finish_owed: true,
            expects_dispatch: false,
        },
        Case {
            name: "end turn with calls",
            output_items: vec![call.clone()],
            stop_reason: tau_proto::ProviderStopReason::EndTurn,
            error: None,
            expected_outcome: tau_proto::OutputLengthContinuationOutcome::Completed,
            expected_finish_owed: false,
            expects_dispatch: true,
        },
    ];
    for (index, case) in cases.into_iter().enumerate() {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path()).expect("start");
        connect_test_tool(&mut h, "successor-tool");
        h.tool_routing.registry.register(
            &crate::test_connection_id("successor-tool"),
            staged_tool_spec("successor_tool"),
        );
        h.submit_user_prompt(test_session_id("s1"), format!("successor matrix {index}"))
            .expect("submit");
        let source = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(reasoning_only_length_response(&source, 3))
            .expect("source response");
        let successor = read_nth_prompt_created(&h, 1);
        let terminal = ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: successor.agent_prompt_id.clone(),
            agent_id: successor.agent_id.clone(),
            output_items: case.output_items,
            stop_reason: case.stop_reason,
            error: case.error,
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
            backend: Some(tau_proto::ProviderBackend {
                kind: tau_proto::ProviderBackendKind::ChatCompletions,
                base_url: "https://example.invalid/v1".to_owned(),
                transport: tau_proto::ProviderBackendTransport::HttpSse,
                stale_chain_fallback: false,
            }),
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        };
        h.handle_provider_response_finished(terminal)
            .expect("successor terminal");
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(source.agent_id.as_str())
            .expect("durable events");
        let terminals = records
            .iter()
            .filter_map(|record| match &record.event {
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == successor.agent_prompt_id =>
                {
                    Some(response)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            terminals.len(),
            1,
            "row {index} ({}) one successor terminal",
            case.name
        );
        let tau_proto::OutputLengthDisposition::ContinuationTerminal {
            outcome,
            outer_turn_finish_owed,
            ..
        } = &terminals[0].output_length_disposition
        else {
            panic!(
                "row {index} ({}) expected a continuation terminal, got {:?}",
                case.name, terminals[0].output_length_disposition
            );
        };
        assert_eq!(
            *outcome, case.expected_outcome,
            "row {index} ({}) outcome",
            case.name
        );
        assert_eq!(
            *outer_turn_finish_owed, case.expected_finish_owed,
            "row {index} ({}) finish bit",
            case.name
        );
        assert_eq!(
            h.tool_routing.tool_runtime.tool_turn.is_empty(),
            !case.expects_dispatch,
            "row {index} ({}) tool dispatch",
            case.name
        );
        assert_eq!(
            h.tool_routing
                .tool_runtime
                .pending_tools
                .contains_key("successor-call"),
            case.expects_dispatch,
            "row {index} ({}) pending call",
            case.name
        );
        h.shutdown().expect("shutdown");
    }
}

fn hold_length_steps(h: &mut Harness) {
    connect_test_tool(h, "length-steps");
    h.handle_extension_event(
        "length-steps",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::AGENT_PROMPT_STEERED),
                EventSelector::Exact(tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept steer and owner");
}

fn pass_length_step(h: &mut Harness) {
    h.handle_intercept_reply(
        &crate::test_connection_id("length-steps"),
        InterceptReply {
            action: InterceptAction::Pass(None),
        },
    )
    .expect("release step");
}

#[test]
fn output_length_cancel_after_steer_retention_retries_only_approved_write() {
    let td = TempDir::new().expect("temp");
    let mut h = echo_harness(td.path()).expect("harness");
    h.submit_user_prompt(test_session_id("s1"), "cancel after rejection".into())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    hold_length_steps(&mut h);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 5))
        .expect("plan");
    reject_next_semantic_admission(&h);
    pass_length_step(&mut h);
    assert_eq!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .len(),
        1
    );
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(source.agent_id),
            agent_prompt_id: None,
        },
    );
    h.retry_pending_agent_publications();
    assert!(
        matches!(
            h.runtime_io
                .publication
                .pending_intercept
                .as_ref()
                .map(|p| &p.event),
            Some(Event::AgentInferenceDispatchStarted(_))
        ),
        "approved steer never repeats interception"
    );
    pass_length_step(&mut h);
    let events = event_log_events(&h);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::AgentPromptSteered(_)))
            .count(),
        1
    );
    let terminals = events.iter().filter(|event| {
        matches!(event,
            Event::ProviderResponseFinished(r) if matches!(
                r.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationTerminal {
                    outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                    ..
                }
            )
        )
    });
    assert_eq!(terminals.count(), 1);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::AgentOuterTurnFinished(_)))
            .count(),
        1
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn output_length_return_during_dormant_steer_still_finishes() {
    check_length_repair(Some(tau_proto::EventName::AGENT_PROMPT_STEERED));
}

#[test]
fn output_length_return_during_dormant_owner_still_finishes() {
    check_length_repair(Some(tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED));
}

#[test]
fn output_length_cold_steer_retry_does_not_activate_sibling() {
    check_length_repair(None);
}

fn check_length_repair(reselect_at: Option<tau_proto::EventName>) {
    let td = TempDir::new().expect("temp");
    let mut h = echo_harness(td.path()).expect("harness");
    h.submit_user_prompt(test_session_id("s1"), "restart before steer".into())
        .expect("submit");
    let source = read_nth_prompt_created(&h, 0);
    hold_length_steps(&mut h);
    h.handle_provider_response_finished(reasoning_only_length_response(&source, 5))
        .expect("plan");
    if reselect_at.is_none() {
        h.runtime_io
            .publication
            .pending_intercept
            .take()
            .expect("steer");
        h.runtime_io.publication.idle_dispatches.clear();
        h.agent_runtime.agent_registry.agents.clear();
        h.agent_runtime.agent_registry.agent_routes.clear();
        h.agent_runtime.agent_registry.session_loaded.clear();
        h.rehydrate_agents_from_session()
            .expect("rehydrate at plan");
    }
    let cid = h.agent_runtime.agent_registry.agent_routes[source.agent_id.as_str()].clone();
    let original = h.selected_head_for_agent(&cid).expect("plan");
    reject_next_semantic_admission(&h);
    pass_length_step(&mut h);
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    let navigate = |h: &mut Harness, head| {
        h.publish_for_agent(
            &cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: source.agent_id.clone(),
                head,
            }),
        )
    };
    let sibling = h
        .append_direct_agent_semantic_event(
            source.agent_id.as_str(),
            tau_core::AgentEventParent::Root,
            Event::AgentUserMessageInjected(tau_proto::AgentUserMessageInjected {
                discovery_context: None,
                agent_id: source.agent_id.clone(),
                text: "passive sibling".into(),
                inference_activation: false,
                message_class: Default::default(),
            }),
        )
        .expect("sibling")
        .selected_head_id
        .expect("node");
    navigate(&mut h, tau_proto::AgentHead::Node(sibling));
    h.retry_pending_agent_publications();
    let mut returned = false;
    for _ in 0..3 {
        let Some(p) = h.runtime_io.publication.pending_intercept.as_ref() else {
            break;
        };
        if Some(p.event.name()) == reselect_at {
            let head = if let Event::AgentInferenceDispatchStarted(owner) = &p.event {
                owner.through
            } else {
                original
            };
            reject_next_semantic_admission(&h);
            pass_length_step(&mut h);
            assert!(
                h.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .contains_key(&cid)
            );
            navigate(&mut h, head);
            returned = true;
        } else {
            pass_length_step(&mut h);
        }
    }
    h.retry_pending_agent_publications();
    h.drain_publish_idle_dispatches();
    h.try_advance_queue();
    assert_eq!(returned, reselect_at.is_some());
    let events = event_log_events(&h);
    let events = &events[events
        .iter()
        .position(|e| matches!(e, Event::AgentHeadMoved(_)))
        .expect("navigation")..];
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::AgentOuterTurnFinished(_)))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::AgentInferenceDispatchStarted(_)))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::AgentPromptSteered(_)))
            .count(),
        1
    );
    assert!(!events.iter().any(|e| matches!(
        e,
        Event::AgentPromptCreated(_) | Event::AgentPromptStarted(_)
    )));
    assert!(h.runtime_io.publication.pending_intercept.is_none());
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}
