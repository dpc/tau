//! Replay and authority tests for the exec final crash boundary.

use super::*;

/// Insert a human activation and explicit Continue before an exec round.
fn exec_trace() -> (Vec<Event>, tau_proto::AgentExecFinal, Event) {
    let trace = automatic_policy_tool_trace(1);
    let mut user = prompt_event(agent_id());
    let Event::AgentPromptSubmitted(prompt) = &mut user else {
        unreachable!()
    };
    prompt.inference_activation = true;
    let first = AgentHead::Node(NodeId::new(0));
    let after_continue = AgentHead::Node(NodeId::new(1));
    let mut events = vec![user];
    let mut finish = trace.finish;
    let Event::AgentOuterTurnFinished(turn) = &mut finish else {
        unreachable!()
    };
    turn.automatic_compaction_decision = None;
    let mut prompt_id = None;
    let mut call_id = None;
    for (_, mut event) in trace.events {
        match &mut event {
            Event::AgentInferenceDispatchStarted(dispatch) => {
                if prompt_id.is_some() {
                    break;
                }
                dispatch.through = first;
            }
            Event::AgentOuterTurnStarted(start) => {
                start.activation =
                    tau_proto::AgentOuterTurnActivation::Journal { occurrence: first };
            }
            Event::AgentPromptStarted(started) => {
                let mut response = tool_calling_response(
                    &agent_id(),
                    started.agent_prompt_id.as_str(),
                    Vec::new(),
                );
                response.stop_reason = tau_proto::ProviderStopReason::Continue;
                events.push(Event::AgentPromptStarted(started.clone()));
                events.push(Event::ProviderResponseFinished(response));
                started.agent_prompt_id = "exec-source".parse().expect("prompt");
                prompt_id = Some(started.agent_prompt_id.clone());
                events.push(Event::AgentInferenceDispatchStarted(
                    tau_proto::AgentInferenceDispatchStarted {
                        agent_id: agent_id(),
                        transaction_id: None,
                        agent_prompt_id: started.agent_prompt_id.clone(),
                        through: after_continue,
                        model: started.model.clone(),
                        operation: tau_proto::PromptOperation::Inference,
                        activation_cut: after_continue,
                        output_length_continuation: None,
                    },
                ));
            }
            Event::ProviderResponseFinished(response) => {
                response.agent_prompt_id = prompt_id.clone().expect("exec prompt");
                let [ContextItem::ToolCall(call)] = response.output_items.as_mut_slice() else {
                    unreachable!()
                };
                call.name = ToolName::new("exec");
            }
            Event::ProviderToolResult(result) => {
                call_id = Some(result.call_id.clone());
                result.tool_name = ToolName::new("exec");
            }
            _ => unreachable!(),
        }
        events.push(event);
    }
    let answer = tau_proto::AgentExecFinal {
        agent_id: agent_id(),
        agent_prompt_id: prompt_id.expect("prompt"),
        outer_turn_id: turn.outer_turn_id.clone(),
        call_id: call_id.expect("call"),
        through: AgentHead::Node(NodeId::new(3)),
        text: "literal 🦀\r\ntau-status: waiting - untouched".to_owned(),
    };
    (events, answer, finish)
}

/// Crash before acceptance retains continuation; after it only the original
/// finish is owed, with assistant history and the tool pair intact.
#[test]
fn exec_final_replays_one_answer_without_reviving_continue() {
    let (mut events, answer, finish) = exec_trace();
    let result = events.pop().expect("result");
    let mut live = AgentTree::from_events(agent_id(), &[]);
    let mut records = Vec::new();
    for event in events {
        append_model_event(&mut live, &mut records, event, "prefix");
    }
    let final_event = Event::AgentExecFinal(answer.clone());
    assert_rejected_model_event(&mut live, final_event.clone(), "open tool");
    assert_eq!(live, AgentTree::from_events(agent_id(), &records));
    assert_eq!(
        live.interrupted_tool_round_outer_turn(),
        Some(answer.outer_turn_id.clone())
    );

    append_model_event(&mut live, &mut records, result, "result");
    assert_eq!(live, AgentTree::from_events(agent_id(), &records));
    assert_eq!(
        live.pending_inference_continuation()
            .expect("continuation")
            .agent_prompt_id,
        answer.agent_prompt_id
    );
    assert_eq!(live.exec_final_outer_turn_finish_repair(), None);
    let seq = live.next_event_seq();
    append_model_event(&mut live, &mut records, final_event.clone(), "final");
    assert_eq!(live, AgentTree::from_events(agent_id(), &records));
    assert_eq!(
        live.assistant_response_node_for_durable_event_seq(seq),
        live.head()
    );
    assert!(matches!(live.current_branch().as_slice(), [
        AgentEntry::UserInput { .. }, AgentEntry::AssistantResponse { .. },
        AgentEntry::AssistantResponse { .. }, AgentEntry::ToolResults { .. },
        AgentEntry::AssistantResponse { provider_response_id: None, backend: None, usage: None, output_items, .. }
    ] if matches!(output_items.as_slice(), [ContextItem::Message(message)]
        if message.role == ContextRole::Assistant
            && message.phase == Some(tau_proto::MessagePhase::FinalAnswer)
            && matches!(message.content.as_slice(), [ContentPart::Text{text}] if text == &answer.text))));
    assert_rejected_model_event(&mut live, final_event.clone(), "duplicate");
    assert_eq!(live.pending_inference_continuation(), None);
    assert_eq!(live.response_continuation_finish_repair(), None);
    assert_eq!(
        live.exec_final_outer_turn_finish_repair(),
        Some(answer.outer_turn_id)
    );
    append_model_event(&mut live, &mut records, finish.clone(), "finish");
    assert_eq!(live, AgentTree::from_events(agent_id(), &records));
    assert_eq!(live.pending_inference_continuation(), None);
    assert_eq!(live.exec_final_outer_turn_finish_repair(), None);
    assert_rejected_model_event(&mut live, finish, "second finish");
    assert_rejected_model_event(&mut live, final_event, "closed turn");
}

/// Success alone cannot stand in for exact call ownership, durable human
/// activation, branch selection, or the bounded answer contract.
#[test]
fn exec_final_rejects_stale_or_ineligible_rounds() {
    let (events, answer, _) = exec_trace();
    let replay = |events: Vec<Event>| {
        let mut tree = AgentTree::from_events(agent_id(), &[]);
        let mut records = Vec::new();
        for event in events {
            append_model_event(&mut tree, &mut records, event, "prefix");
        }
        tree
    };
    let mut live = replay(events.clone());
    assert!(live.can_accept_exec_final(&answer));
    for bad in [
        tau_proto::AgentExecFinal {
            call_id: "other".into(),
            ..answer.clone()
        },
        tau_proto::AgentExecFinal {
            agent_prompt_id: "other".parse().expect("prompt"),
            ..answer.clone()
        },
        tau_proto::AgentExecFinal {
            through: AgentHead::Root,
            ..answer.clone()
        },
        tau_proto::AgentExecFinal {
            text: " \n".to_owned(),
            ..answer.clone()
        },
        tau_proto::AgentExecFinal {
            text: "é".repeat(tau_proto::EXEC_FINAL_MAX_BYTES / 2 + 1),
            ..answer.clone()
        },
    ] {
        assert_rejected_model_event(&mut live, Event::AgentExecFinal(bad), "invalid");
    }
    for head in [AgentHead::Root, answer.through] {
        live.apply_event(&Event::AgentHeadMoved(AgentHeadMoved {
            agent_id: agent_id(),
            head,
        }));
        assert!(!live.can_accept_exec_final(&answer));
    }
    let mut delegated = events.clone();
    let Event::AgentPromptSubmitted(prompt) = &mut delegated[0] else {
        unreachable!()
    };
    prompt.submission_source = tau_proto::PromptSubmissionSource::DelegatedTask;
    assert!(!replay(delegated).can_accept_exec_final(&answer));
    let mut background = events;
    let Some(Event::ProviderToolResult(result)) = background.last_mut() else {
        unreachable!()
    };
    result.kind = ToolResultKind::BackgroundPlaceholder;
    assert!(!replay(background).can_accept_exec_final(&answer));
}

/// EndTurn cannot settle a prior Continue while an aggregate owes inference.
/// Synthetic cancellation and a plain answer both remove that debt.
#[test]
fn explicit_response_continuation_finish_respects_tool_aggregate() {
    for terminal in ["result", "cancelled", "no calls"] {
        let (mut events, answer, _) = exec_trace();
        let result = events.pop().expect("result");
        let Event::ProviderResponseFinished(response) = events.last_mut().expect("response") else {
            unreachable!()
        };
        response.stop_reason = tau_proto::ProviderStopReason::EndTurn;
        // A failed response does not rearm the output-length budget;
        // isolate the aggregate predicate from that independent guard.
        response.error = Some("synthetic failure".to_owned());
        match terminal {
            "result" => events.push(result),
            "cancelled" => events.push(Event::ToolCancelled(tau_proto::ToolCancelled {
                call_id: answer.call_id,
                tool_name: ToolName::new("exec"),
                tool_type: ToolType::Function,
                output: None,
                captured_output: None,
                presentation: Default::default(),
                display: None,
            })),
            _ => response.output_items.clear(),
        }
        let mut live = AgentTree::from_events(agent_id(), &[]);
        let mut records = Vec::new();
        for event in events {
            append_model_event(&mut live, &mut records, event, terminal);
        }
        assert_eq!(live, AgentTree::from_events(agent_id(), &records));
        let owes = terminal == "result";
        assert_eq!(live.pending_tool_round_continuation().is_some(), owes);
        assert_eq!(live.pending_inference_boundary().is_some(), owes);
        assert_eq!(
            live.response_continuation_finish_repair(),
            (!owes).then_some(answer.outer_turn_id),
            "{terminal}"
        );
    }
}

/// A late continuation query needs only call facts. The subsequent exec
/// answer must see the original native data and exact provider arguments.
#[test]
fn packed_round_preserves_continuation_exec_and_replay() {
    let (events, answer, finish) = exec_trace();
    let mut tree = AgentTree::from_events(agent_id(), &[]);
    let mut records = Vec::new();
    for mut event in events {
        match &mut event {
            Event::ProviderResponseFinished(response) => {
                if let [ContextItem::ToolCall(call)] = response.output_items.as_mut_slice() {
                    call.raw_arguments_json = Some("{  }".to_owned());
                    let raw = format!(
                        r#"{{ "type":"reasoning", "opaque" : "{}" }}"#,
                        "🦀".repeat(2048)
                    );
                    let reasoning =
                        tau_proto::OpaqueProviderItem::from_raw_json(raw).expect("opaque");
                    response
                        .output_items
                        .insert(0, ContextItem::Reasoning(reasoning));
                }
            }
            Event::ProviderToolResult(result) => {
                result.result = tau_proto::CborValue::Text("🦀\r\n".repeat(2048))
            }
            _ => {}
        }
        append_model_event(&mut tree, &mut records, event, "round");
    }
    assert_eq!(tree.pack_idle_slice(0, |_| false), None);
    assert!(tree.has_complete_tool_round_for(tree.head(), &answer.call_id));
    assert!(tree.pending_inference_continuation().is_some());
    assert!(matches!(
        tree.current_branch().as_slice(),
        [.., AgentEntry::AssistantResponse { output_items, .. }, AgentEntry::ToolResults { items }]
            if output_items.is_packed() && items.is_packed()
    ));
    append_model_event(
        &mut tree,
        &mut records,
        Event::AgentExecFinal(answer),
        "exec",
    );
    append_model_event(&mut tree, &mut records, finish, "finish");
    assert_eq!(tree, AgentTree::from_events(agent_id(), &records));
}
