use tau_proto::{BridgeReceiverOutcome, UiCreateAgentOutcome, UiCreateAgentRejection};

use super::*;
use crate::internal_tools::{InternalAgentState, InternalToolHost};

#[derive(Clone, Copy, Debug)]
enum Creation {
    Bridge,
    Ui,
    UiPrompt,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Load {
    RejectInline,
    RejectParked,
    CommitParked,
}

/// Ordinary creation has no start coordinator. A membership rejection must
/// retire the provisional endpoint even after the caller has returned.
#[test]
fn ordinary_first_membership_settles_runtime_and_request() {
    for creation in [Creation::Bridge, Creation::Ui, Creation::UiPrompt] {
        for load in [Load::RejectInline, Load::RejectParked, Load::CommitParked] {
            check_creation(creation, load);
        }
    }
}

fn check_creation(creation: Creation, load: Load) {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    // A same-role sender would itself be selected by Ensure.
    let role = h.config.available_roles["engineer"].clone();
    h.config.available_roles.insert("sender".to_owned(), role);
    let sender =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "sender");
    let client = connect_test_client(&mut h, "ui", tau_proto::ClientKind::Ui);
    connect_ready_message_publisher(&mut h, "bridge", "test-bridge");
    if load == Load::RejectInline {
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("owner")
            .reject_admissions_after_for_test(1, 1);
    } else {
        connect_test_tool(&mut h, "load-gate");
        h.handle_extension_event(
            "load-gate",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::SESSION_AGENT_LOADED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("hold membership");
    }
    match creation {
        Creation::Bridge => {
            let outcome = bridge_receiver::resolve(
                &mut h,
                Some("engineer"),
                tau_proto::BridgeReceiverMode::Ensure {
                    preferred_agent_id: None,
                },
            );
            if load == Load::RejectInline {
                assert!(
                    matches!(
                        outcome,
                        BridgeReceiverOutcome::Error {
                            kind: tau_proto::BridgeReceiverErrorKind::CreationFailed,
                            ..
                        }
                    ),
                    "{outcome:?}"
                );
            } else {
                assert_eq!(
                    outcome,
                    BridgeReceiverOutcome::Unavailable {
                        reason: tau_proto::BridgeReceiverUnavailable::NotReady
                    }
                );
            }
        }
        Creation::Ui | Creation::UiPrompt => {
            let prompt = matches!(creation, Creation::UiPrompt);
            h.handle_ui_create_agent_from(
                &crate::test_connection_id("ui"),
                tau_proto::UiCreateAgent {
                    response_schema: None,
                    request_id: "create".to_owned(),
                    session_id: h.session_runtime.current_session_id.clone(),
                    role: "engineer".to_owned(),
                    model_override: None,
                    effort_override: None,
                    metadata: Vec::new(),
                    initial_prompt: prompt.then(|| "hello".to_owned()),
                    literal: true,
                    message_class: tau_proto::PromptMessageClass::User,
                    originator: tau_proto::PromptOriginator::User,
                    ctx_id: prompt.then(|| "initial".to_owned()),
                    parent_agent: None,
                    ephemeral: false,
                },
            )
            .expect("create");
        }
    }
    let agent = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStarted(e) if e.agent_id != sender => Some(e.agent_id),
            _ => None,
        })
        .expect("independent creation committed");
    if load != Load::RejectInline {
        assert!(h.history_load_is_pending(&agent));
        // A peer ACK can wait for membership, but local sends return inline.
        let result = h.publish_agent_delivery_with_advice(
            &sender,
            agent.to_string(),
            "too early".into(),
            tau_proto::AgentMessageKind::Message,
            None,
        );
        // Only prompt-free UI creation can report success before the gate.
        let replied = client.lock().expect("client").iter().any(|frame| {
            matches!(
                peel_inner_event(&frame.frame),
                Some(Event::UiCreateAgentResult(result)) if result.request_id == "create"
            )
        });
        assert_eq!(replied, matches!(creation, Creation::Ui));
        if load == Load::RejectParked {
            reject_next_semantic_admission(&h);
        }
        h.handle_extension_event(
            "load-gate",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release membership");
        assert!(!event_log_events(&h).iter().any(|event| matches!(
            event,
            Event::AgentMessageReceived(_) | Event::AgentMessageSent(_)
        )));
        assert!(
            result
                .expect_err("provisional recipient")
                .contains("still loading")
        );
    }
    if !matches!(creation, Creation::Bridge) {
        let frames = client.lock().expect("client");
        let results = frames
            .iter()
            .filter_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::UiCreateAgentResult(result)) if result.request_id == "create" => {
                    Some(&result.outcome)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1, "{creation:?} {load:?}");
        match (creation, load) {
            (_, Load::RejectInline) => assert!(matches!(
                results[0],
                UiCreateAgentOutcome::Rejected {
                    reason: UiCreateAgentRejection::CreationFailed,
                    ..
                }
            )),
            (Creation::UiPrompt, Load::RejectParked) => assert!(
                matches!(results[0], UiCreateAgentOutcome::Rejected { reason: UiCreateAgentRejection::InitialPromptFailed, agent_id: Some(id), .. } if id == &agent)
            ),
            _ => {
                let initial_prompt = if matches!(creation, Creation::UiPrompt) {
                    tau_proto::UiCreateAgentInitialPrompt::Queued
                } else {
                    tau_proto::UiCreateAgentInitialPrompt::Absent
                };
                assert_eq!(
                    results[0],
                    &UiCreateAgentOutcome::Created {
                        agent_id: agent.clone(),
                        initial_prompt
                    }
                );
            }
        }
    }
    let committed = load == Load::CommitParked;
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .roster_loaded
            .contains(&agent),
        committed
    );
    if !committed {
        assert_retired(&mut h, &sender, &agent);
    }
    h.shutdown().expect("shutdown");
    drop(h);
    let mut resumed =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert_eq!(
        resumed
            .agent_runtime
            .agent_registry
            .roster_ever_loaded
            .contains(&agent),
        committed
    );
    resumed.shutdown().expect("shutdown");
}

fn assert_retired(h: &mut Harness, sender: &AgentId, agent: &AgentId) {
    let registry = &h.agent_runtime.agent_registry;
    assert!(!registry.roster_valid);
    assert!(!registry.agent_routes.contains_key(agent));
    assert!(!registry.session_loaded.contains(agent));
    assert!(!registry.session_ever_loaded.contains(agent));
    assert!(!registry.navigation_modes.contains_key(agent));
    assert!(!h.history_load_is_pending(agent));
    assert!(
        !h.prompt_coordination
            .context_discovery
            .pending_agents
            .contains_key(agent)
    );
    h.finalize_agent_discovery(agent).expect("late readiness");
    let events = event_log_events(h);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::AgentRuntimeUnavailable(u) if &u.agent_id == agent))
            .count(),
        1
    );
    assert!(events.iter().all(
        |e| !matches!(e, Event::SessionAgentUnloaded(u) if &u.agent_id == agent)
            && !matches!(e, Event::AgentStatsUpdated(s) if &s.agent_id == agent)
            && !matches!(e, Event::AgentUserInteractionRecorded(_))
            && !matches!(e, Event::AgentPromptSubmitted(_))
    ));
    let summaries = InternalToolHost::new(h).current_agent_summaries();
    assert_eq!(
        summaries
            .iter()
            .find(|row| row.agent_id == agent.as_str())
            .expect("stopped agent")
            .state,
        InternalAgentState::Stopped
    );
    let error = h
        .publish_agent_delivery_with_advice(
            sender,
            agent.to_string(),
            "hello".into(),
            tau_proto::AgentMessageKind::Message,
            None,
        )
        .expect_err("sender rejected");
    assert!(error.contains("stopped message recipient"));
}
