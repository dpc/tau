//! Idle policy tests advance the production deadline cut without sleeping.

use std::collections::BTreeMap;

use tau_config::settings::{
    CompactionPolicy, CompactionPolicyThreshold, ContextPolicyPoint, ContextPolicyWhen,
};

use super::super::lifecycle::connect_socket_ui;
use super::*;
use crate::agent::PendingMessageWakeSource;

pub(super) fn idle_policy(seconds: u64, threshold: u64) -> CompactionPolicy {
    CompactionPolicy {
        enable: true,
        threshold: CompactionPolicyThreshold::Tokens(threshold),
        when: ContextPolicyWhen {
            at: ContextPolicyPoint::Idle,
            idle: Some(format!("{seconds}s").try_into().expect("delay")),
            statuses: Some(vec![tau_proto::AgentWorkStatusPhase::Done]),
        },
    }
}

fn configure(h: &mut Harness) {
    enable_remote_compaction_for_test_model(h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    let role = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role");
    role.compactions = BTreeMap::from([("boundary".to_owned(), idle_policy(300, 100))]);
}

fn setup(h: &mut Harness) -> AgentId {
    configure(h);
    ensure_test_user_agent(h)
}

fn starts(h: &Harness) -> usize {
    event_log_count(h, |event| {
        matches!(event, Event::AgentStandaloneCompactionStarted(_))
    })
}

/// Earliest eligible rules coalesce once, without creating a follow-up
/// inference.
#[test]
fn idle_compaction_coalesces_due_rules_without_inference() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = setup(&mut h);
    let role = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role");
    role.compactions.extend([
        ("also".to_owned(), idle_policy(300, 150)),
        ("later".to_owned(), idle_policy(600, 50)),
        ("high".to_owned(), idle_policy(1, 201)),
    ]);
    let before = Instant::now();
    let prompt = establish_exact_provider_usage(&mut h, &cid, 200);
    let deadline = h.next_idle_compaction_deadline().expect("armed");
    assert_eq!(h.next_runtime_deadline(), Some(deadline));
    assert!(deadline >= before + Duration::from_secs(300));
    assert!(deadline <= Instant::now() + Duration::from_secs(300));
    h.process_runtime_deadlines_at(deadline - Duration::from_nanos(1));
    assert_eq!(starts(&h), 0);
    drive_turn_floor(&mut h, deadline);
    assert_eq!(starts(&h), 1);
    let start = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStandaloneCompactionStarted(start) => Some(start),
            _ => None,
        })
        .expect("start");
    assert_eq!(start.resume_through, None);
    let tau_proto::StandaloneCompactionTrigger::AutomaticThresholdEvidence { evidence } =
        start.trigger
    else {
        panic!("threshold evidence");
    };
    assert_eq!(evidence.provider_prompt_id, prompt);
    assert_eq!(evidence.threshold, tau_proto::TokenCount::new(100));
    assert_eq!(
        evidence.threshold_source,
        tau_proto::CompactionThresholdSource::NamedPolicies {
            names: vec!["also".to_owned(), "boundary".to_owned()]
        }
    );
    let compact = read_nth_prompt_created(&h, 1);
    h.handle_provider_response_finished(provider_text_response(
        &compact.agent_prompt_id,
        compact.agent_id,
        "summary",
    ))
    .expect("summary");
    h.process_runtime_deadlines_at(deadline + Duration::from_secs(600));
    h.try_advance_queue();
    assert_eq!(starts(&h), 1);
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        2
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentOuterTurnStarted(_))),
        1
    );
    assert!(h.next_idle_compaction_deadline().is_none());
    h.shutdown().expect("shutdown");
}

/// A follow-up can reuse context and arm a new opportunity at its own finish.
#[test]
fn idle_compaction_follow_up_cancels_and_rearms() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = setup(&mut h);
    establish_exact_provider_usage(&mut h, &cid, 200);
    let first = h.next_idle_compaction_deadline().expect("armed");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("one more thing".into()))
        .expect("follow up");
    assert!(h.next_idle_compaction_deadline().is_none());
    let next = read_nth_prompt_created(&h, 1);
    assert_eq!(next.operation, tau_proto::PromptOperation::Inference);
    let mut response = provider_text_response(&next.agent_prompt_id, next.agent_id, "done");
    response.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 200,
        ..Default::default()
    });
    h.handle_provider_response_finished(response)
        .expect("follow-up accepted");
    let second = h.next_idle_compaction_deadline().expect("rearmed");
    assert!(second > first);
    h.process_runtime_deadlines_at(first);
    assert_eq!(starts(&h), 0);
    drive_turn_floor(&mut h, second);
    assert_eq!(starts(&h), 1);
    h.shutdown().expect("shutdown");
}

/// A queued wake, lost usage authority, or stale phase at expiry discards the
/// timer.
#[test]
fn idle_compaction_rechecks_authority_and_queued_work() {
    for cause in ["wake", "usage", "status", "model"] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = setup(&mut h);
        establish_exact_provider_usage(&mut h, &cid, 200);
        let deadline = h.next_idle_compaction_deadline().expect("armed");
        let agent = h
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        match cause {
            "wake" => {
                agent
                    .dispatch
                    .pending_message_wakes
                    .push_back(crate::agent::PendingMessageWake {
                        ui_context_item: None,
                        source: PendingMessageWakeSource::MessageFact {
                            durable_event_seq: tau_core::PersistedAgentEventSeq::new(0),
                            identity: None,
                        },
                        node_id: None,
                        activation_observation: None,
                        source_observation: None,
                        delivery_schedule: None,
                    })
            }
            "usage" => agent.execution.context_input_tokens = None,
            "model" => agent.execution.context_usage_model = Some("test/other".into()),
            "status" => agent.turn.terminal_status_was_available = true,
            _ => unreachable!(),
        }
        drive_turn_floor(&mut h, deadline);
        assert_eq!(starts(&h), 0, "{cause}");
        assert!(h.next_idle_compaction_deadline().is_none());
        h.shutdown().expect("shutdown");
    }
}

/// Neither eager decisions nor explicit UI compaction leave a timer competing.
#[test]
fn idle_compaction_yields_to_eager_and_manual_work() {
    for eager in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let cid = setup(&mut h);
        if eager {
            let role = h
                .config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role");
            let mut policy = idle_policy(300, 100);
            policy.when.at = ContextPolicyPoint::OuterTurnFinished;
            policy.when.idle = None;
            role.compactions.insert("eager".into(), policy);
        }
        establish_exact_provider_usage(&mut h, &cid, 200);
        if !eager {
            assert!(h.next_idle_compaction_deadline().is_some());
            let target = durable_agent_id_for_conversation(&h, &cid);
            h.handle_compact_request(
                crate::harness::harness_connection_id(),
                test_session_id("s1"),
                Some(target.as_str()),
            );
        }
        assert_eq!(starts(&h), 1, "eager={eager}");
        assert!(h.next_idle_compaction_deadline().is_none());
        h.shutdown().expect("shutdown");
    }
}

/// A rejected protected start leaves no durable decision, retry or inference.
#[test]
fn idle_compaction_rejected_start_is_forgotten() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = setup(&mut h);
    establish_exact_provider_usage(&mut h, &cid, 200);
    let deadline = h.next_idle_compaction_deadline().expect("armed");
    reject_next_semantic_admission(&h);
    drive_turn_floor(&mut h, deadline);
    h.drain_publish_idle_dispatches();
    h.try_advance_queue();
    h.process_runtime_deadlines_at(deadline + Duration::from_secs(600));
    assert_eq!(starts(&h), 0);
    assert!(h.next_idle_compaction_deadline().is_none());
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        1
    );
    h.shutdown().expect("shutdown");
}

/// Restart forgets the opportunity but preserves a committed standalone start.
#[test]
fn idle_compaction_restart_cuts() {
    for started in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let start = |reason| {
            quiet_provider_harness_for_with_start_reason_storage_mode_and_hook(
                "s1",
                &state,
                reason,
                crate::HarnessStorageMode::Durable,
                Some(Box::new(configure)),
            )
            .expect("start with idle policy")
        };
        let target;
        let deadline;
        {
            let mut h = start(tau_proto::SessionStartReason::Initial);
            let cid = ensure_test_user_agent(&mut h);
            target = durable_agent_id_for_conversation(&h, &cid);
            establish_exact_provider_usage(&mut h, &cid, 200);
            deadline = h.next_idle_compaction_deadline().expect("armed");
            if started {
                drive_turn_floor(&mut h, deadline);
            }
            assert_eq!(starts(&h), usize::from(started));
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(target.as_str())
                .expect("records");
            let cold = tau_core::AgentTree::from_events(target.clone(), &records);
            assert_eq!(
                cold.standalone_compaction_recovery(),
                h.session_runtime
                    .agent_store
                    .agent(target.as_str())
                    .expect("tree")
                    .standalone_compaction_recovery()
            );
            h.shutdown().expect("shutdown");
        }
        wait_for_session_unlock(&state, "s1");
        let mut h = start(tau_proto::SessionStartReason::Resume);
        ensure_test_user_agent(&mut h);
        assert!(h.next_idle_compaction_deadline().is_none());
        h.process_runtime_deadlines_at(deadline + Duration::from_secs(600));
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(target.as_str())
            .expect("records");
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(record.event, Event::AgentStandaloneCompactionStarted(_)))
                .count(),
            usize::from(started)
        );
        let recovery = h
            .session_runtime
            .agent_store
            .agent(target.as_str())
            .expect("tree")
            .standalone_compaction_recovery();
        if started {
            assert!(matches!(
                recovery,
                Some(tau_core::StandaloneCompactionRecovery::Blocked { .. })
            ));
        } else {
            assert!(recovery.is_none());
        }
        h.shutdown().expect("shutdown");
    }
}

/// Cancellation supplies no usage itself; a completed tool round can supply it.
#[test]
fn idle_compaction_cancellation_requires_an_exact_observation() {
    for post_tool in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        enable_test_role_tools(&mut h, &["self_info"]);
        let cid = setup(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("task".into()))
            .expect("dispatch");
        let initial = read_nth_prompt_created(&h, 0);
        if post_tool {
            let mut response = provider_tool_response(
                &initial,
                "idle-test-tool",
                "self_info",
                CborValue::Map(Vec::new()),
            );
            response.usage = Some(tau_proto::ProviderTokenUsage {
                prompt_sent_tokens: 200,
                ..Default::default()
            });
            h.handle_provider_response_finished(response)
                .expect("tool round");
            assert!(h.next_idle_compaction_deadline().is_none());
        }
        h.finalize_canceled_in_flight_prompt(&cid);
        assert_eq!(h.next_idle_compaction_deadline().is_some(), post_tool);
        if let Some(deadline) = h.next_idle_compaction_deadline() {
            drive_turn_floor(&mut h, deadline);
        }
        h.try_advance_queue();
        assert_eq!(starts(&h), usize::from(post_tool));
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty()
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(initial.agent_id.as_str())
            .expect("records");
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(record.event, Event::AgentOuterTurnFinished(_)))
                .count(),
            1
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(
                    record.event,
                    Event::AgentPromptTerminated(_) | Event::ProviderResponseFinished(_)
                ))
                .count(),
            1 + usize::from(post_tool)
        );
        let cold = tau_core::AgentTree::from_events(initial.agent_id.clone(), &records);
        assert_eq!(
            cold.standalone_compaction_recovery(),
            h.session_runtime
                .agent_store
                .agent(initial.agent_id.as_str())
                .expect("tree")
                .standalone_compaction_recovery()
        );
        h.shutdown().expect("shutdown");
    }
}

/// A dormant policy cannot postpone shutdown, even when both deadlines elapse
/// during the same receive.
#[test]
fn idle_compaction_does_not_keep_a_session_alive() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = setup(&mut h);
    establish_exact_provider_usage(&mut h, &cid, 200);
    let deadline = h.next_idle_compaction_deadline().expect("armed");
    h.config.accepted_harness_settings.session_idle_shutdown =
        Some("1s".parse().expect("duration"));
    h.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
    let now = Instant::now();
    h.checkpoint_idle_session(now, true);
    assert_eq!(
        h.runtime_io.idle_session.deadline(),
        Some(now + Duration::from_secs(1))
    );
    drive_turn_floor(&mut h, deadline);
    assert_eq!(starts(&h), 0);
    h.shutdown().expect("shutdown");
}

/// A UI submission already received when the deadline passes must get the
/// existing context, even while mandatory deadlines are catching up.
#[test]
fn idle_compaction_yields_to_received_follow_up() {
    use crate::harness::RuntimeEventWait;
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = setup(&mut h);
    let (connection_id, _reader) = connect_socket_ui(&mut h);
    establish_exact_provider_usage(&mut h, &cid, 200);
    let deadline = h.next_idle_compaction_deadline().expect("armed");
    let message =
        HarnessInputMessage::emit(Event::UiPromptSubmitted(tau_proto::UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: true,
            session_id: h.session_runtime.current_session_id.clone(),
            text: "quick follow-up".to_owned(),
            agent_id: durable_agent_id_for_conversation(&h, &cid),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        }));
    let frame_bytes = tau_proto::ProtocolMessageBytes::new(
        tau_proto::encode_message_to_vec(&message)
            .expect("encode")
            .len() as u64,
    )
    .expect("frame");
    h.runtime_io
        .tx
        .send(HarnessEvent::FromConnection {
            connection_id: connection_id.clone(),
            message: Box::new(message),
            frame_bytes,
            decoded_at: Instant::now(),
        })
        .expect("queue");
    loop {
        h.runtime_io.runtime_event_receive_cut = Some(deadline);
        let RuntimeEventWait::Event(event) = h.next_runtime_event() else {
            panic!("expected queued ingress");
        };
        let received = matches!(&event, HarnessEvent::FromConnection {connection_id:source,..} if source == &connection_id);
        h.handle_runtime_event(event, &mut 0).expect("dispatch");
        if received {
            break;
        }
    }
    assert_eq!(h.runtime_io.turn_floor_release, Some(deadline));
    while h.runtime_io.turn_floor_release.is_some() {
        let event = h.runtime_io.rx.try_recv().expect("release behind ingress");
        let event = h.expand_component_ingress_wake(event);
        h.handle_runtime_event(event, &mut 0)
            .expect("handle queued release");
    }
    assert_eq!(starts(&h), 0);
    assert!(h.next_idle_compaction_deadline().is_none());
    assert_eq!(
        read_nth_prompt_created(&h, 1).operation,
        tau_proto::PromptOperation::Inference
    );
    h.shutdown().expect("shutdown");
}
