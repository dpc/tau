//! Tests for cancellation and background behavior.

use std::collections::HashSet;

use super::super::super::CancelTarget;
use super::super::agent_unload;
use super::*;
use crate::agent::PendingPromptSource;
use crate::background_completion_outcome::BackgroundErrorOutcome;

fn completion_receipt_matches(value: &CborValue, call: &str, outcome: &str) -> bool {
    matches!(value, CborValue::Map(fields) if fields.len() == 2)
        && cbor_map_text(value, "cause") == Some(call)
        && cbor_map_text(value, "outcome") == Some(outcome)
}

/// Probe exact wait at the held startup publication boundary, independently
/// of provider dispatch (which is itself blocked on the repair).
#[test]
fn held_restart_repair_settles_exact_wait_and_queues_passive_notice_only_on_commit() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    seed_background_placeholder(&state, "lost-bg", "slow_bg");
    seed_agent_loaded(&state, "s1", "other");
    let mut h = echo_harness_with_start_reason_before_session_init(
        "s1",
        &state,
        tau_proto::SessionStartReason::Resume,
        Box::new(|h| {
            connect_test_tool(h, "repair-interceptor");
            h.handle_extension_event(
                "repair-interceptor",
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(
                        tau_proto::EventName::TOOL_BACKGROUND_ERROR,
                    )],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("hold repair");
        }),
    )
    .expect("resume");
    let owner = ensure_test_user_agent(&mut h);
    let target = ToolCallId::from("lost-bg");
    let notice = restored_background_notice(target.as_str());
    let mut wait = wait_no_args_call("repair-wait");
    wait.arguments = CborValue::Map(vec![("tool_call_id".into(), "lost-bg".into())]);
    h.handle_wait_tool_call(&owner, &wait, ToolName::new("wait"))
        .expect("exact wait");
    assert!(
        h.installed_notification_wait_kind(&owner).is_some(),
        "exact wait must register"
    );
    assert!(h.wait_call_is_backgrounded_for_test(&target));
    assert_eq!(h.wait_tool_terminal_observation(&owner, &target), None);
    assert!(
        h.take_pending_restore_prompts_for_user_prompt(&owner)
            .iter()
            .all(|p| p.text != notice)
    );
    h.handle_extension_event(
        "repair-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release repair");
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(result) if result.call_id == wait.id && completion_receipt_matches(&result.result, "lost-bg", "error")
    )));
    assert_eq!(
        h.wait_tool_terminal_observation(&owner, &target),
        Some(persisted_background_terminal(&h, &owner, "lost-bg"))
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptCreated(_)
    )));
    let other = h.agent_runtime.agent_registry.agent_routes["other"].clone();
    for (cid, notice_count) in [(&other, 0), (&owner, 1), (&owner, 1)] {
        h.dispatch_prompt_for_agent(cid, PendingPrompt::user("after restore".into()))
            .expect("submit real user input");
        assert_eq!(
            agent_event_count(
                &h,
                |event| matches!(event, Event::AgentPromptSubmitted(prompt)
            if prompt.text == notice && prompt.agent_id == owner && !prompt.inference_activation)
            ),
            notice_count
        );
        let prompt = active_prompt_for(&h, cid);
        h.handle_provider_response_finished(provider_text_response(&prompt, cid.clone(), "done"))
            .expect("finish prompt");
    }
    h.shutdown().expect("shutdown");
}

/// The canonical marker survives missing observation evidence. Older journals
/// need the exact classified terminal; sentinel text alone proves nothing.
#[test]
fn cold_restart_notice_requires_repair_provenance() {
    for (marked, classified, cancelled) in [
        (true, false, false),
        (false, true, false),
        (false, false, false),
        (false, false, true),
    ] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        seed_background_placeholder(&state, "lost-bg", "slow_bg");
        let resume = || {
            quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
                .expect("resume")
        };
        let mut h = resume();
        let mut records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test("main")
            .expect("records")
            .to_vec();
        h.shutdown().expect("shutdown");
        drop(h);
        records.retain(|r| classified || !matches!(r.event, Event::AgentToolTerminalClassified(_)));
        for (index, r) in records.iter_mut().enumerate() {
            r.seq = tau_core::PersistedAgentEventSeq::new(index as u64);
            if let Event::ToolBackgroundError(error) = &mut r.event {
                assert!(error.restart_repair);
                error.restart_repair = marked;
                if cancelled {
                    error.outcome = tau_proto::ToolBackgroundErrorOutcome::Cancelled;
                }
            }
        }
        super::interrupted_inference::install_agent_crash_cut(&state, "main", &records);
        let mut h = resume();
        let owner = ensure_test_user_agent(&mut h);
        let notice = restored_background_notice("lost-bg");
        assert_eq!(
            h.take_pending_restore_prompts_for_user_prompt(&owner)
                .iter()
                .any(|p| p.text == notice),
            marked || classified
        );
        let wait = wait_no_args_call("read-legacy");
        h.handle_wait_tool_call(&owner, &wait, ToolName::new("wait"))
            .expect("wait");
        assert!(event_log_contains_any_source(
            &h,
            |event| matches!(event, Event::ToolResult(result)
            if result.call_id == wait.id && completion_receipt_matches(&result.result, "lost-bg", if cancelled { "canceled" } else { "error" }))
        ));
        h.shutdown().expect("shutdown");
    }
}

/// A crash can interrupt both a background tool and the inference following
/// its placeholder. Repair the tool before retrying inference with queued
/// input.
#[test]
fn repaired_background_tool_allows_interrupted_inference_to_resume() {
    assert_repaired_background_tool_allows_resume(RepairAdmission::Immediate);
}

#[test]
fn retained_background_repair_allows_interrupted_inference_to_resume_on_commit() {
    assert_repaired_background_tool_allows_resume(RepairAdmission::CapacityWake);
}

#[test]
fn extension_frame_retry_before_capacity_wake_resumes_interrupted_inference() {
    assert_repaired_background_tool_allows_resume(RepairAdmission::ExtensionFrame);
}

#[derive(Clone, Copy)]
enum RepairAdmission {
    Immediate,
    CapacityWake,
    ExtensionFrame,
}

fn assert_repaired_background_tool_allows_resume(admission: RepairAdmission) {
    let retain_repair = !matches!(admission, RepairAdmission::Immediate);
    let (td, mut h) = setup_routed_test_tool_calls_with_background(
        &["lost-bg"],
        "slow_bg",
        Some(tau_proto::BackgroundSupport::Instant),
    );
    let state = td.path().join("state");
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let interrupted = active_prompt_for(&h, &cid);
    h.publish_event(
        Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
        Event::MessageDelivered(tau_proto::MessageDelivered::new(
            tau_proto::MessagePublisherId::parse("test-bridge").expect("publisher"),
            tau_proto::MessageAgentTarget::new(agent.as_str()),
            tau_proto::MessageFactId::new("queued-work"),
            tau_proto::MessageParty {
                stable_id: "external".to_owned(),
                display_name: None,
                sender_auth: None,
                sender_trust: None,
            },
            None,
            "queued before crash",
        )),
    );
    let cut = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("pre-crash journal")
        .to_vec();
    h.shutdown().expect("shutdown");
    drop(h);
    super::interrupted_inference::install_agent_crash_cut(&state, agent.as_str(), &cut);

    let mut h = echo_harness_with_start_reason_before_session_init(
        "s1",
        &state,
        tau_proto::SessionStartReason::Resume,
        Box::new(move |h| {
            if retain_repair {
                connect_test_tool(h, "repair-interceptor");
                h.handle_extension_event(
                    "repair-interceptor",
                    TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                        selectors: vec![EventSelector::Exact(
                            tau_proto::EventName::TOOL_BACKGROUND_ERROR,
                        )],
                        priority: InterceptionPriority::new(0),
                    })),
                )
                .expect("intercept restart repair");
            }
        }),
    )
    .expect("resume interrupted inference");
    if retain_repair {
        reject_next_semantic_admission(&h);
        h.handle_extension_event(
            "repair-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("reject repair admission");
        assert_eq!(
            durable_background_outcome_counts(&h, &agent, "lost-bg"),
            (0, 0)
        );
        assert!(!event_log_contains_any_source(&h, |event| matches!(
            event,
            Event::AgentPromptCreated(_) | Event::ProviderResponseFinished(_)
        )));
        if matches!(admission, RepairAdmission::ExtensionFrame) {
            h.handle_extension_event(
                "repair-interceptor",
                TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
                    historical_selectors: vec![],
                    live_selectors: vec![],
                })),
            )
            .expect("retry repair on extension traffic");
            assert!(
                event_log_contains_any_source(&h, |event| matches!(
                    event, Event::AgentPromptCreated(prompt) if prompt.agent_prompt_id != interrupted
                )),
                "the extension frame alone must dispatch the successor"
            );
        }
        h.handle_publication_capacity_ready();
    }
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    assert_eq!(
        durable_background_outcome_counts(&h, &agent, "lost-bg"),
        (0, 1)
    );
    let recovered = records.iter().filter(|record| {
        matches!(&record.event, Event::ProviderResponseFinished(response)
            if response.agent_prompt_id == interrupted && response.interrupted_retry)
    });
    assert_eq!(
        recovered.count(),
        1,
        "the committed repair must release the interrupted inference"
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count(),
        1
    );
    let mut successor = read_nth_prompt_created(&h, 0);
    assert_ne!(successor.agent_prompt_id, interrupted);
    assert_eq!(
        serde_json::to_string(&successor.context)
            .expect("successor context")
            .matches("queued before crash")
            .count(),
        1
    );
    if matches!(admission, RepairAdmission::Immediate) {
        h.handle_provider_response_finished(provider_text_response(
            &successor.agent_prompt_id,
            agent.clone(),
            "finished without waiting",
        ))
        .expect("finish recovered turn");
        assert_unread_restored_receipt_blocks_teardown(&mut h, &cid, &agent);
        h.submit_user_prompt(
            test_session_id("s1"),
            "wait for the recovered tool".to_owned(),
        )
        .expect("start another turn");
        successor = read_nth_prompt_created(&h, 1);
    }
    h.handle_provider_response_finished(provider_tool_response(
        &successor,
        "wait-lost",
        "wait",
        CborValue::Map(vec![("tool_call_id".into(), "lost-bg".into())]),
    ))
    .expect("wait for repaired call");
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(result) if result.call_id.as_str() == "wait-lost"
        && completion_receipt_matches(&result.result, "lost-bg", "error"))));
    let source = h
        .persisted_tool_call_ref(&cid, &"lost-bg".into())
        .expect("source declaration");
    let wait = h
        .persisted_tool_call_ref(&cid, &"wait-lost".into())
        .expect("wait declaration");
    let terminal = persisted_background_terminal(&h, &cid, "lost-bg");
    assert_eq!(
        agent_event_count(&h, |event| matches!(event,
            Event::AgentToolWaitSettled(settled) if settled.wait_call == wait &&
            matches!(settled.outcome, tau_proto::ToolWaitOutcome::CompletionDelivered {
                source_call, source_terminal, ..
            } if source_call == source && source_terminal == terminal)
        )),
        1,
        "the provider wait must settle against the committed repair exactly once"
    );
    h.shutdown().expect("shutdown");
}

/// Exercise operator unload and the idle loop's shutdown gate with no in-flight
/// work to keep the owner alive. Returning to the original branch allows idle
/// shutdown again and leaves the receipt available to the caller.
fn assert_unread_restored_receipt_blocks_teardown(
    h: &mut Harness,
    cid: &AgentId,
    agent_id: &tau_proto::AgentId,
) {
    let connection = crate::test_connection_id("receipt-operator");
    let frames = connect_test_client_with_origin(
        h,
        connection.as_str(),
        tau_proto::ClientKind::Ui,
        ConnectionOrigin::Socket,
    );
    let request = agent_unload::request(agent_id.clone());
    h.handle_client_message(
        &connection,
        HarnessInputMessage::UnloadSessionAgent(request.clone()),
    )
    .expect("request operator unload");
    assert_eq!(
        agent_unload::directed_outcome(&frames, &request),
        Some(tau_proto::UnloadSessionAgentOutcome::AgentBusy)
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agent_routes.get(agent_id),
        Some(cid),
        "busy unload must preserve the existing route"
    );
    assert!(!event_log_contains_any_source(h, |event| matches!(event,
        Event::SessionAgentUnloaded(unloaded) if &unloaded.agent_id == agent_id
    )));

    h.config.accepted_harness_settings.session_idle_shutdown =
        Some("1s".parse().expect("duration"));
    let delay = Duration::from_secs(1);
    h.runtime_io.idle_session = IdleSession::new(Some(delay));
    let now = Instant::now();
    h.checkpoint_idle_session(now, true);
    assert_eq!(h.runtime_io.idle_session.deadline(), Some(now + delay));

    let saved_head = h.agent_runtime.agent_registry.agents[cid]
        .identity
        .head
        .expect("restored branch");
    let navigate = |h: &mut Harness, target| {
        h.handle_ui_navigate_tree(
            &connection,
            tau_proto::UiNavigateTree {
                session_id: test_session_id("s1"),
                target_agent_id: Some(agent_id.clone()),
                target,
            },
        )
        .expect("navigate tree");
    };
    navigate(h, tau_proto::UiTreeNavigationTarget::Root);
    let after_deadline = now + 2 * delay;
    h.checkpoint_idle_session(after_deadline, false);
    assert_eq!(
        h.runtime_io.idle_session.deadline(),
        None,
        "idle expiry would lose the unread receipt off its declaration branch"
    );
    navigate(h, tau_proto::UiTreeNavigationTarget::Node(saved_head));
    h.checkpoint_idle_session(after_deadline, false);
    assert!(
        h.runtime_io.idle_session.deadline().is_some(),
        "returning to the declaration branch makes idle shutdown safe again"
    );
}

/// An accepted producer cancellation needs no observed harness request. Its
/// typed outcome and available diagnostics survive live and cold exact/plural
/// waits without deriving cancellation from prose or inventing causal evidence.
#[test]
fn unsolicited_cancellation_preserves_live_and_restored_wait_outcome() {
    for cold in [false, true] {
        for plural in [false, true] {
            let td = TempDir::new().expect("tempdir");
            let state = td.path().join("state");
            let mut h = echo_harness(&state).expect("start");
            h.config.selected_model = Some("test/model".into());
            connect_ready_configured_extension(
                &mut h,
                "cancel-worker",
                "cancel-worker",
                tau_proto::ClientKind::Tool,
            );
            let connection = crate::test_connection_id("cancel-worker");
            h.tool_routing.registry.register(
                &connection,
                instant_background_test_tool_spec("cancel_work"),
            );
            let cid = ensure_test_user_agent(&mut h);
            let agent = durable_agent_id_for_conversation(&h, &cid);
            start_background_tool_and_finish_placeholder_turn(
                &mut h,
                &cid,
                "cancel-source",
                "cancel_work",
            );
            assert!(
                !h.tool_routing
                    .tool_runtime
                    .pending_cancellation_observations
                    .contains_key("cancel-source")
            );
            h.handle_extension_event_inner(
                &connection,
                Event::ToolCancelledReported(tau_proto::ToolCancelled {
                    output: Some(
                        if plural {
                            "available cancellation diagnostic"
                        } else {
                            ""
                        }
                        .into(),
                    ),
                    captured_output: Some(tau_proto::ToolFinalOutput {
                        outcome: None,
                        text: "forged capture".into(),
                        omitted_bytes: 0,
                    }),
                    call_id: "cancel-source".into(),
                    tool_name: ToolName::new("cancel_work"),
                    tool_type: tau_proto::ToolType::Function,
                    presentation: Default::default(),
                    display: None,
                }),
            )
            .expect("unsolicited cancellation");
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(agent.as_str())
                .expect("records");
            let error = records
                .iter()
                .find_map(|record| match &record.event {
                    Event::ToolBackgroundError(error)
                        if error.call_id.as_str() == "cancel-source" =>
                    {
                        Some(error)
                    }
                    _ => None,
                })
                .expect("canonical cancellation");
            assert_eq!(
                error.outcome,
                tau_proto::ToolBackgroundErrorOutcome::Cancelled
            );
            let capture = error.captured_output.as_ref().expect("available capture");
            assert_eq!(
                capture.outcome,
                Some(tau_proto::ToolCompletionOutcome::Cancelled)
            );
            if plural {
                assert!(capture.text.contains("available cancellation diagnostic"));
            } else {
                assert!(
                    capture.text.is_empty(),
                    "available empty output stays empty"
                );
            }
            assert!(!capture.text.contains("forged capture"));
            assert!(
                records.iter().any(|record| matches!(
                    &record.event,
                    Event::AgentToolTerminalClassified(classified)
                        if classified.cause == tau_proto::ToolTerminalCause::Unknown
                )),
                "explicit cancellation must not invent a request cause"
            );
            let deadline = h
                .next_notification_delivery_deadline()
                .expect("completion advice");
            h.process_runtime_deadlines_at(deadline);
            let prompt = active_prompt_for(&h, &cid);
            let live_context = event_log_events(&h)
                .into_iter()
                .find_map(|event| match event {
                    Event::AgentPromptCreated(created) if created.agent_prompt_id == prompt => {
                        Some(serde_json::to_string(&created.context).expect("live context"))
                    }
                    _ => None,
                })
                .expect("completion followup context");
            assert!(
                live_context.contains("status: canceled"),
                "status must reach the model without wait"
            );
            let replayed = tau_core::AgentTree::try_from_events(agent.clone(), &records)
                .expect("replay final source");
            assert!(materialized_source_text(&replayed).contains("status: canceled"));
            assert!(!live_context.contains("<tool_completion"));
            h.handle_provider_response_finished(provider_text_response(
                &prompt,
                agent.clone(),
                "done",
            ))
            .expect("finish followup");
            if cold {
                h.shutdown().expect("shutdown");
                drop(h);
                wait_for_session_unlock(&state, "s1");
                h = quiet_provider_harness_with_start_reason(
                    &state,
                    tau_proto::SessionStartReason::Resume,
                )
                .expect("cold restore");
            }
            let cid = ensure_test_user_agent(&mut h);
            let mut wait = wait_no_args_call("cancel-receipt");
            wait.arguments = if plural {
                CborValue::Map(vec![(
                    CborValue::Text("tool_call_ids".into()),
                    CborValue::Array(vec![CborValue::Text("cancel-source".into())]),
                )])
            } else {
                CborValue::Map(vec![(
                    CborValue::Text("tool_call_id".into()),
                    CborValue::Text("cancel-source".into()),
                )])
            };
            h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
                .expect("wait");
            assert!(
                event_log_contains_any_source(&h, |event| {
                    let Event::ToolResult(result) = event else {
                        return false;
                    };
                    if result.call_id != wait.id {
                        return false;
                    }
                    let receipt = if plural {
                        let Some(CborValue::Array(results)) =
                            tau_proto::cbor_field(&result.result, "results")
                        else {
                            return false;
                        };
                        if results.len() != 1 {
                            return false;
                        }
                        &results[0]
                    } else {
                        &result.result
                    };
                    completion_receipt_matches(receipt, "cancel-source", "canceled")
                }),
                "cold={cold} plural={plural}"
            );
            h.shutdown().expect("final shutdown");
        }
    }
}

/// Retained canonical source and errors do not keep finished durable work
/// alive. Idle shutdown preserves source recovery and exact/bare completion
/// receipts on cold resume without weakening unload or repeating source text in
/// waits.
#[test]
fn unread_background_completion_allows_idle_shutdown_and_cold_wait() {
    for (failed, summary) in [(false, false), (false, true), (true, false)] {
        for exact in [false, true] {
            let td = TempDir::new().expect("tempdir");
            let state = td.path().join("state");
            let mut h = echo_harness(&state).expect("start");
            h.config.selected_model = Some("test/model".into());
            connect_ready_configured_extension(
                &mut h,
                "idle-worker",
                "idle-worker",
                tau_proto::ClientKind::Tool,
            );
            let connection = crate::test_connection_id("idle-worker");
            h.tool_routing
                .registry
                .register(&connection, instant_background_test_tool_spec("idle_work"));
            let cid = ensure_test_user_agent(&mut h);
            let agent_id = durable_agent_id_for_conversation(&h, &cid);
            start_background_tool_and_finish_placeholder_turn(
                &mut h,
                &cid,
                "idle-source",
                "idle_work",
            );
            h.config.accepted_harness_settings.session_idle_shutdown =
                Some("1s".parse().expect("duration"));
            h.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
            h.checkpoint_idle_session(Instant::now(), false);
            assert_eq!(h.runtime_io.idle_session.deadline(), None, "running tool");
            let output = if summary {
                "x".repeat(16 * 1024)
            } else if failed {
                restored_background_notice("idle-source")
            } else {
                "original output".to_owned()
            };
            let event = if failed {
                Event::ToolErrorReported(tool_error("idle-source", "idle_work", &output))
            } else {
                Event::ToolResultReported(final_tool_result("idle-source", "idle_work", &output))
            };
            h.handle_extension_event_inner(&connection, event)
                .expect("complete");
            let deadline = h
                .next_notification_delivery_deadline()
                .expect("completion advice");
            h.process_runtime_deadlines_at(deadline);
            let prompt = active_prompt_for(&h, &cid);
            h.handle_provider_response_finished(provider_text_response(
                &prompt,
                agent_id.clone(),
                "finished without waiting",
            ))
            .expect("finish completion followup");
            assert!(event_log_contains_any_source(&h, |event| matches!(
                event,
                Event::AgentPromptSubmitted(prompt)
                    if prompt.internal_kind == Some(tau_proto::InternalPromptKind::BackgroundToolCompletion)
                        && prompt.text.contains("status: terminal")
                        && !prompt.text.contains(&output)
            )));
            assert!(
                h.agent_has_accepted_work(&cid, &agent_id),
                "unload must not discard unread output"
            );
            assert!(!h.agent_has_idle_preventing_work(&cid, &agent_id));
            let saved_head = h.agent_runtime.agent_registry.agents[&cid]
                .identity
                .head
                .expect("completed branch");
            h.handle_ui_navigate_tree(
                &crate::test_connection_id("ui"),
                tau_proto::UiNavigateTree {
                    session_id: test_session_id("s1"),
                    target_agent_id: Some(agent_id.clone()),
                    target: tau_proto::UiTreeNavigationTarget::Root,
                },
            )
            .expect("leave the declaration's branch");
            assert!(
                h.agent_has_idle_preventing_work(&cid, &agent_id),
                "cold resume cannot recover a declaration outside the selected branch"
            );
            h.checkpoint_idle_session(Instant::now(), false);
            assert_eq!(h.runtime_io.idle_session.deadline(), None);
            h.handle_ui_navigate_tree(
                &crate::test_connection_id("ui"),
                tau_proto::UiNavigateTree {
                    session_id: test_session_id("s1"),
                    target_agent_id: Some(agent_id.clone()),
                    target: tau_proto::UiTreeNavigationTarget::Node(saved_head),
                },
            )
            .expect("restore original branch");
            assert!(!h.agent_has_idle_preventing_work(&cid, &agent_id));
            // The same retained output cannot justify shutdown when either
            // storage authority is memory-only.
            h.session_runtime.storage_mode = crate::HarnessStorageMode::MemoryOnly;
            assert!(h.agent_has_idle_preventing_work(&cid, &agent_id));
            h.session_runtime.storage_mode = crate::HarnessStorageMode::Durable;
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("agent")
                .identity
                .persistence = tau_core::AgentPersistenceMode::Ephemeral;
            assert!(h.agent_has_idle_preventing_work(&cid, &agent_id));
            h.agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("agent")
                .identity
                .persistence = tau_core::AgentPersistenceMode::Durable;
            let now = Instant::now();
            h.checkpoint_idle_session(now, false);
            assert_eq!(
                h.runtime_io.idle_session.deadline(),
                Some(now + Duration::from_secs(1))
            );
            h.runtime_io
                .idle_session
                .checkpoint(now - Duration::from_secs(2), false, true);
            h.run_event_loop(None).expect("idle shutdown");
            h.shutdown().expect("shutdown");
            assert!(h.session_runtime.shutdown_published);
            drop(h);

            let mut h = quiet_provider_harness_with_start_reason(
                &state,
                tau_proto::SessionStartReason::Resume,
            )
            .expect("cold resume");
            let cid = ensure_test_user_agent(&mut h);
            if !failed && !summary && exact {
                assert_unread_restored_receipt_blocks_teardown(&mut h, &cid, &agent_id);
            }
            if failed {
                assert!(
                    h.take_pending_restore_prompts_for_user_prompt(&cid)
                        .iter()
                        .all(|p| p.text != output),
                    "a routed producer error is not evidence of restart, even with identical text"
                );
            }
            assert!(
                h.idle_recoverable_background_completion(&"idle-source".into(), &cid),
                "cold replay must rebuild exact declaration ancestry"
            );
            let mut wait = wait_no_args_call("cold-wait");
            if exact {
                wait.arguments = CborValue::Map(vec![(
                    CborValue::Text("tool_call_id".to_owned()),
                    CborValue::Text("idle-source".to_owned()),
                )]);
            }
            h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
                .expect("retrieve retained output");
            assert!(
                event_log_contains_any_source(&h, |event| match event {
                    Event::ToolResult(result) =>
                        result.call_id == wait.id
                            && completion_receipt_matches(
                                &result.result,
                                "idle-source",
                                if failed { "error" } else { "completed" }
                            ),
                    _ => false,
                }),
                "failed={failed} summary={summary} exact={exact}"
            );
            assert!(
                !h.idle_recoverable_background_completion(&"idle-source".into(), &cid),
                "wait consumes the restored result exactly once"
            );
            if !failed && !summary && exact {
                let request = agent_unload::request(agent_id);
                let frames = connect_test_client_with_origin(
                    &mut h,
                    "post-wait-operator",
                    tau_proto::ClientKind::Ui,
                    ConnectionOrigin::Socket,
                );
                h.handle_client_message(
                    &crate::test_connection_id("post-wait-operator"),
                    HarnessInputMessage::UnloadSessionAgent(request.clone()),
                )
                .expect("unload after wait");
                assert_eq!(
                    agent_unload::directed_outcome(&frames, &request),
                    Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
                );
            }
            h.shutdown().expect("shutdown resumed harness");
        }
    }
}

/// Consuming background output through waits or direct control delivery
/// releases unload protection in either wait/completion order. Running work
/// remains busy; after consumption the real event loop can expire a
/// fresh window.
#[test]
fn consumed_background_wait_allows_idle_shutdown() {
    for (mode, failed) in [
        ("bare", false),
        ("exact", false),
        ("direct", false),
        ("bare", true),
        ("exact", true),
        ("direct", true),
    ] {
        for complete_first in [false, true] {
            if mode == "direct" && !complete_first {
                continue;
            }
            let td = TempDir::new().expect("tempdir");
            let mut h = echo_harness(td.path().join("state")).expect("start");
            h.config.selected_model = Some("test/model".into());
            connect_ready_configured_extension(
                &mut h,
                "idle-worker",
                "idle-worker",
                tau_proto::ClientKind::Tool,
            );
            let connection = crate::test_connection_id("idle-worker");
            h.tool_routing
                .registry
                .register(&connection, instant_background_test_tool_spec("idle_work"));
            let cid = ensure_test_user_agent(&mut h);
            let agent_id = durable_agent_id_for_conversation(&h, &cid);
            start_background_tool_and_finish_placeholder_turn(
                &mut h,
                &cid,
                "idle-source",
                "idle_work",
            );
            assert!(h.agent_has_accepted_work(&cid, &agent_id));
            h.config.accepted_harness_settings.session_idle_shutdown =
                Some("1s".parse().expect("duration"));
            h.runtime_io.idle_session = IdleSession::new(Some(Duration::from_secs(1)));
            h.checkpoint_idle_session(Instant::now(), false);
            assert_eq!(h.runtime_io.idle_session.deadline(), None);
            let complete = |h: &mut Harness| {
                let event = if failed {
                    Event::ToolErrorReported(tool_error("idle-source", "idle_work", "failed"))
                } else {
                    Event::ToolResultReported(final_tool_result("idle-source", "idle_work", "done"))
                };
                h.handle_extension_event_inner(&connection, event)
                    .expect("complete source");
            };
            if complete_first {
                complete(&mut h);
                assert!(h.agent_has_accepted_work(&cid, &agent_id));
            }
            let mut wait = wait_no_args_call("idle-wait");
            if mode == "exact" {
                wait.arguments = CborValue::Map(vec![(
                    CborValue::Text("tool_call_id".to_owned()),
                    CborValue::Text("idle-source".to_owned()),
                )]);
            }
            if mode == "direct" {
                let prompts_before =
                    event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_)));
                let notice_deadline = h
                    .next_notification_delivery_deadline()
                    .expect("delayed notice");
                h.consume_wait_background_completion(&cid, &ToolCallId::from("idle-source"));
                h.process_notification_delivery_deadlines_at(
                    notice_deadline + Duration::from_secs(1),
                );
                assert_eq!(
                    event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
                    prompts_before
                );
            } else {
                h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
                    .expect("wait");
            }
            if !complete_first {
                complete(&mut h);
            }
            assert!(
                mode == "direct"
                    || event_log_contains_any_source(&h, |event| match event {
                        Event::ToolResult(result) =>
                            result.call_id == wait.id
                                && completion_receipt_matches(
                                    &result.result,
                                    "idle-source",
                                    if failed { "error" } else { "completed" }
                                ),
                        _ => false,
                    })
            );
            if matches!(
                h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
                AgentTurnState::AgentThinking { .. }
            ) {
                let prompt = active_prompt_for(&h, &cid);
                h.handle_provider_response_finished(provider_text_response(
                    &prompt,
                    agent_id.clone(),
                    "done",
                ))
                .expect("finish followup");
            }
            assert!(
                !h.agent_has_accepted_work(&cid, &agent_id),
                "consumed output blocks idle: mode={mode}, complete_first={complete_first}, failed={failed}"
            );
            let now = Instant::now();
            h.checkpoint_idle_session(now, false);
            assert_eq!(
                h.runtime_io.idle_session.deadline(),
                Some(now + Duration::from_secs(1))
            );
            // Move the monotonic test clock back, without sleeping or extending
            // the production timeout, then exercise the actual shutdown
            // decision.
            h.runtime_io
                .idle_session
                .checkpoint(now - Duration::from_secs(2), false, true);
            h.run_event_loop(None).expect("idle loop exits");
            h.shutdown().expect("shutdown");
            assert!(h.session_runtime.shutdown_published);
        }
    }
}

/// Background terminal events are harness-derived records. Extensions must not
/// be able to inject them directly into an agent log.
#[test]
fn provider_owner_validation_rejects_external_background_result() {
    let (_td, mut h) = setup_routed_test_tool_call("owner-background-call", "owned_tool");

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-wrong"),
        Event::ToolBackgroundResult(tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: "owner-background-call".into(),
            tool_name: ToolName::new("owned_tool"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("spoofed background".to_owned()),
            originator: tau_proto::PromptOriginator::User,

            display: None,
        }),
    )
    .expect("wrong background result ignored");

    assert!(
        h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key("owner-background-call")
    );
    assert!(!event_log_contains(&h, "conn-wrong", |event| matches!(
        event,
        Event::ToolBackgroundResult(result) if result.call_id.as_str() == "owner-background-call"
    )));

    h.shutdown().expect("shutdown");
}

#[test]
fn provider_owner_validation_rejects_external_background_error() {
    let (_td, mut h) = setup_routed_test_tool_call("owner-background-error-call", "owned_tool");

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-wrong"),
        Event::ToolBackgroundError(tau_proto::ToolBackgroundError {
            restart_repair: false,
            outcome: Default::default(),
            captured_output: None,
            call_id: "owner-background-error-call".into(),
            tool_name: ToolName::new("owned_tool"),
            tool_type: tau_proto::ToolType::Function,
            message: "spoofed background error".to_owned(),
            details: None,
            originator: tau_proto::PromptOriginator::User,

            display: None,
        }),
    )
    .expect("wrong background error ignored");

    assert!(
        h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key("owner-background-error-call")
    );
    assert!(!event_log_contains(&h, "conn-wrong", |event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id.as_str() == "owner-background-error-call"
    )));

    h.shutdown().expect("shutdown");
}

/// Regression: a backgrounded call remains tracked after its synthetic
/// placeholder closes the foreground, while later tool calls dispatch normally.
/// The real background result must clear only the actual-running state.
#[test]
fn background_result_clears_actual_running_call_without_blocking_later_tool() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let tool_events = connect_ready_configured_extension(
        &mut h,
        "conn-bg-result-drain",
        "configured-conn-bg-result-drain",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-result-drain"),
        scheduled_test_tool_spec("bg_update", tau_proto::BackgroundSupport::Instant),
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-result-drain"),
        scheduled_test_tool_spec("queued_update", tau_proto::BackgroundSupport::Never),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-bg-result-drain");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid);
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: "bg-update-running".into(),
                name: ToolName::new("bg_update"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "queued-update".into(),
                name: ToolName::new("queued_update"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
        ],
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("tool response");

    assert_eq!(
        tool_invoke_call_ids(&tool_events),
        vec!["bg-update-running".to_owned(), "queued-update".to_owned()]
    );
    assert_eq!(background_placeholder_count(&h, "bg-update-running"), 1);
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"bg-update-running".into())
    );
    assert_eq!(h.tool_routing.tool_runtime.tool_turn.pending_len(), 0);
    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-bg-result-drain"),
        Event::ToolResultReported(final_tool_result(
            "bg-update-running",
            "bg_update",
            "background output",
        )),
    )
    .expect("background result accepted");

    assert_eq!(
        tool_invoke_call_ids(&tool_events),
        vec!["bg-update-running".to_owned(), "queued-update".to_owned()]
    );
    assert_eq!(background_result_count(&h, "bg-update-running"), 1);
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"bg-update-running".into())
    );
    assert_eq!(h.tool_routing.tool_runtime.tool_turn.pending_len(), 0);
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("bg-update-running")
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("queued-update")
    );

    h.shutdown().expect("shutdown");
}

/// Regression: disconnect cleanup can synthesize errors for more than one
/// backgrounded call from the same dead provider without touching unrelated
/// calls that have already dispatched to another provider.
#[test]
fn disconnect_background_errors_do_not_affect_other_inflight_tools() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _dead_events = connect_test_tool(&mut h, "conn-bg-disconnect-batch");
    let live_events = connect_test_tool(&mut h, "conn-bg-disconnect-live");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-disconnect-batch"),
        scheduled_test_tool_spec("dead_bg_shared", tau_proto::BackgroundSupport::Instant),
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-disconnect-batch"),
        scheduled_test_tool_spec("dead_bg_update", tau_proto::BackgroundSupport::Instant),
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-disconnect-live"),
        scheduled_test_tool_spec("live_queued_update", tau_proto::BackgroundSupport::Never),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-bg-disconnect-batch");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid);
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: "b-bg-shared".into(),
                name: ToolName::new("dead_bg_shared"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "a-bg-update".into(),
                name: ToolName::new("dead_bg_update"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "z-queued-update".into(),
                name: ToolName::new("live_queued_update"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
        ],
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("tool response");

    assert_eq!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .get("b-bg-shared")
            .map(|provider_id| provider_id.as_str()),
        Some("conn-bg-disconnect-batch")
    );
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .get("a-bg-update")
            .map(|provider_id| provider_id.as_str()),
        Some("conn-bg-disconnect-batch")
    );
    assert_eq!(
        tool_invoke_call_ids(&live_events),
        vec!["z-queued-update".to_owned()]
    );
    assert_eq!(h.tool_routing.tool_runtime.tool_turn.pending_len(), 0);
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"a-bg-update".into())
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"b-bg-shared".into())
    );

    h.handle_disconnect(&crate::test_connection_id("conn-bg-disconnect-batch"));

    assert_eq!(
        tool_invoke_call_ids(&live_events),
        vec!["z-queued-update".to_owned()]
    );
    assert_eq!(background_error_count(&h, "a-bg-update"), 1);
    assert_eq!(background_error_count(&h, "b-bg-shared"), 1);
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("a-bg-update")
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("b-bg-shared")
    );
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .get("z-queued-update")
            .map(|provider_id| provider_id.as_str()),
        Some("conn-bg-disconnect-live")
    );

    h.shutdown().expect("shutdown");
}

/// A terminal cancellation from a non-owner must not poison the tool round
/// before the routed provider returns the real result.
#[test]
fn provider_owner_validation_rejects_wrong_tool_cancelled() {
    let (_td, mut h) = setup_routed_test_tool_call("owner-cancelled-call", "owned_tool");

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-wrong"),
        Event::ToolCancelledReported(tau_proto::ToolCancelled {
            output: None,
            captured_output: None,
            presentation: Default::default(),
            call_id: "owner-cancelled-call".into(),
            tool_name: ToolName::new("owned_tool"),
            tool_type: tau_proto::ToolType::Function,
            display: None,
        }),
    )
    .expect("wrong cancellation ignored");

    assert!(
        h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key("owner-cancelled-call")
    );
    assert!(event_log_contains(&h, "conn-wrong", |event| matches!(
        event,
        Event::ToolCancelledReported(cancelled)
            if cancelled.call_id.as_str() == "owner-cancelled-call"
    )));

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-owner"),
        Event::ToolResultReported(final_tool_result(
            "owner-cancelled-call",
            "owned_tool",
            "real output",
        )),
    )
    .expect("owner result accepted");

    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key("owner-cancelled-call")
    );
    assert!(event_log_contains(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::ToolResult(result)
                if result.call_id.as_str() == "owner-cancelled-call"
                    && matches!(&result.result, CborValue::Text(text) if text == "real output")
        )
    ));

    h.shutdown().expect("shutdown");
}

/// Cancelling a routed tool publishes the durable broadcast cancellation
/// request and the local terminal `ToolCancelled` event. Extensions observe the
/// event log instead of receiving point-to-point cancellation frames.
#[test]
fn cancel_publishes_tool_cancel_request() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _owner_events = connect_test_tool(&mut h, "conn-cancel-owner");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-cancel-owner"),
        shared_test_tool_spec("cancel_tool"),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-cancel-tool");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    let target_agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: crate::parse_agent_id(&target_agent_id),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "cancel-call".into(),
            name: ToolName::new("cancel_tool"),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("tool call routed");

    watch_working(&mut h, &cid);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&target_agent_id)),
            agent_prompt_id: None,
        },
    );

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelRequest(request) if request.target_call_id.as_str() == "cancel-call"
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelled(cancelled) if cancelled.call_id.as_str() == "cancel-call"
    )));

    assert_cancelled_status(&h, &cid);
    h.shutdown().expect("shutdown");
}

/// User cancellation of an active turn discards every ordinary queued
/// interactive prompt while preserving only the reserved output-length
/// continuation class.
#[test]
fn cancel_clears_ordinary_queued_human_prompts() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    seed_agent_thinking(&mut h, &cid, "sp-cancel-queued-human");
    let target_agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    let pending = &mut h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("conversation")
        .dispatch
        .pending_prompts;
    pending.push_back(PendingPrompt::human_ui("first queued prompt".to_owned()));
    pending.push_back(PendingPrompt::output_length_continuation());
    pending.push_back(PendingPrompt::human_ui("second queued prompt".to_owned()));

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&target_agent_id)),
            agent_prompt_id: None,
        },
    );

    let pending = &h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts;
    assert_eq!(pending.len(), 1);
    assert!(
        pending
            .front()
            .is_some_and(PendingPrompt::is_output_length_continuation)
    );
    h.shutdown().expect("shutdown");
}

/// Regression: live user cancellation of a turn with an already-backgrounded
/// call must keep a queued internal completion notice on the live branch. The
/// notice should not auto-advance immediately, otherwise canceling a turn could
/// cause the model to restart solely to observe harness-authored cancellation.
#[test]
fn live_cancel_backgrounded_tool_queues_completion_notice_without_advancing() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let cid = ensure_test_user_agent(&mut h);
    let target_agent_id = durable_agent_id_for_conversation(&h, &cid);
    let call_id: ToolCallId = "live-cancel-bg-call".into();
    connect_ready_configured_extension(
        &mut h,
        "live-worker",
        "live-worker",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("live-worker"),
        instant_background_test_tool_spec("live_cancel_bg_tool"),
    );
    start_background_tool_and_finish_placeholder_turn(
        &mut h,
        &cid,
        call_id.as_str(),
        "live_cancel_bg_tool",
    );
    seed_tools_running(&mut h, &cid, vec![call_id.clone()]);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("conversation")
        .dispatch
        .pending_prompts
        .push_back(PendingPrompt::user(
            "queued user prompt to discard".to_owned(),
        ));

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&target_agent_id)),
            agent_prompt_id: None,
        },
    );

    let completion_prompt = background_completion_prompt(&call_id);
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::ToolBackgroundError(error) if error.call_id == call_id
        )),
        1,
        "events: {:?}",
        event_log_events(&h)
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::Idle
    ));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_none()
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| prompt.text == completion_prompt
                && prompt.is_passive_background_completion()),
        "live branch should retain the internal background completion notice"
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .all(PendingPrompt::is_passive_background_completion),
        "live cancel should still discard stale non-internal queued prompts"
    );
    h.try_advance_queue();
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSubmitted(submitted) if submitted.text == completion_prompt
    )));
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::Idle
    ));

    let submission = h
        .submit_user_prompt(test_session_id("s1"), "continue after cancel".to_owned())
        .expect("submit follow-up user prompt");
    assert_eq!(submission, PromptSubmission::Dispatched);
    assert!(
        event_log_contains_any_source(&h, |event| matches!(
            event,
                Event::AgentPromptSubmitted(submitted)
                if submitted.text == completion_prompt
                    && submitted.message_class == tau_proto::PromptMessageClass::Internal
                    && submitted.internal_kind
                        == Some(tau_proto::InternalPromptKind::BackgroundToolCompletion)
                    && !submitted.trusted_internal_spans.is_empty()
        )),
        "events: {:?}",
        event_log_events(&h)
    );
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSubmitted(submitted)
            if submitted.text == "continue after cancel"
                && submitted.message_class == tau_proto::PromptMessageClass::User
    )));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != completion_prompt),
        "follow-up user prompt should consume the passive background notice"
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call_id)
    );

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(target_agent_id.as_str())
        .expect("records");
    let terminal = records
        .iter()
        .find(|r| {
            matches!(&r.event,
                Event::ToolBackgroundError(error) if error.call_id == call_id
                    && error.outcome == tau_proto::ToolBackgroundErrorOutcome::Cancelled
                    && error.captured_output.is_none()
            )
        })
        .expect("uncaptured cancellation");
    assert!(records.iter().any(|r| matches!(&r.event,
        Event::AgentToolTerminalClassified(classified) if classified.terminal == terminal.observation_id
            && classified.cause == tau_proto::ToolTerminalCause::LifecycleTeardown
    )));
    let cold =
        tau_core::AgentTree::try_from_events(target_agent_id, &records).expect("cold replay");
    let context = crate::prompt::assemble_prompt_context_from(&cold, cold.head()).context;
    let live = read_nth_prompt_created(&h, 1);
    for items in [&live.context, &context] {
        let text = serde_json::to_string(items).expect("context");
        assert_eq!(text.matches("status: canceled").count(), 1, "{text}");
        assert!(text.contains("reason: Tool call canceled"));
        assert!(!text.contains("<tool_completion"));
    }

    let wait = wait_no_args_call("read-live-cancel");
    h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
        .expect("consume cancellation");
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(result) if result.call_id == wait.id
            && completion_receipt_matches(&result.result, call_id.as_str(), "canceled")
    )));

    h.shutdown().expect("shutdown");
}

/// Regression: live cancellation must include backgrounded calls that have
/// already left `ToolsRunning.remaining_calls` while a sibling foreground tool
/// keeps the same turn active. Otherwise the background placeholder would stay
/// unresolved until the background task eventually reported back.
#[test]
fn live_cancel_tools_running_includes_already_backgrounded_siblings() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _tool_events = connect_test_tool(&mut h, "conn-live-mixed-cancel");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-live-mixed-cancel"),
        instant_background_test_tool_spec("live_bg_tool"),
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-live-mixed-cancel"),
        shared_test_tool_spec("live_foreground_tool"),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-live-mixed-cancel");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    let target_agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    let bg_call_id: ToolCallId = "live-bg-sibling".into();
    let fg_call_id: ToolCallId = "live-fg-sibling".into();
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: crate::parse_agent_id(&target_agent_id),
        output_items: vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: bg_call_id.clone(),
                name: ToolName::new("live_bg_tool"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: fg_call_id.clone(),
                name: ToolName::new("live_foreground_tool"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
        ],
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("mixed tool turn starts");

    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&bg_call_id)
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::ToolsRunning { .. }
    ));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&target_agent_id)),
            agent_prompt_id: None,
        },
    );

    assert_eq!(background_error_count(&h, bg_call_id.as_str()), 1);
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelled(cancelled) if cancelled.call_id == fg_call_id
    )));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelled(cancelled) if cancelled.call_id == bg_call_id
    )));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| {
                prompt.text == background_completion_prompt(&bg_call_id)
                    && prompt.is_passive_background_completion()
            }),
        "backgrounded sibling should receive a passive completion notice"
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&bg_call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&bg_call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&fg_call_id)
    );

    h.shutdown().expect("shutdown");
}

/// Background progress without a structured display cannot update the live
/// row and must not produce a canonical fact.
#[test]
fn backgrounded_tool_progress_without_display_is_not_published() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _ = connect_ready_configured_extension(
        &mut h,
        "conn-slow",
        "configured-slow",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-slow"),
        ToolSpec {
            exec_signature: None,
            cancellable: true,
            provider_scope: None,
            name: ToolName::new("slow"),
            model_visible_name: None,
            description: None,
            parameters: None,
            tool_type: tau_proto::ToolType::Function,
            format: None,
            tags: Vec::new(),
            enabled_by_default: true,
            background_support: Some(tau_proto::BackgroundSupport::Instant),
            examples: Vec::new(),
        },
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-bg-progress");
    seed_agent_thinking(&mut h, &cid, "sp-bg-progress");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    h.publish_for_agent(
        &cid,
        Event::UiPromptSubmitted(UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "run slow".to_owned(),
            agent_id: tau_proto::AgentId::parse("agent").expect("agent id"),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        }),
    );
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "slow-call".into(),
            name: ToolName::new("slow"),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("background tool call");

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-slow"),
        Event::ToolProgressReported(tau_proto::ToolProgress {
            call_id: "slow-call".into(),
            tool_name: ToolName::new("slow"),
            message: Some("running shell command".to_owned()),
            progress: None,
            display: None,
        }),
    )
    .expect("submit message-only progress");

    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolProgress(progress) if progress.call_id.as_str() == "slow-call"
    )));

    h.shutdown().expect("shutdown");
}

/// Regression: a background placeholder without a later background result/error
/// means the real tool was lost across cold restore. Resume must publish a
/// durable background error, fold an internal interruption note before the next
/// user prompt, and let `wait` consume the restored error instead of hanging.
#[test]
fn resumed_lost_background_tool_gets_error_and_wait_returns() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_background_placeholder(&sp, "lost-bg", "slow_bg");

    let mut h =
        quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let notice = restored_background_notice("lost-bg");

    assert_eq!(background_error_count(&h, "lost-bg"), 1);
    assert!(event_log_contains(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::ToolBackgroundError(error)
                if error.call_id.as_str() == "lost-bg" && error.message == notice
        )
    ));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptCreated(_)
    )));

    h.submit_user_prompt(test_session_id("s1"), "after restore".to_owned())
        .expect("submit first resumed prompt");
    let first_prompt = read_nth_prompt_created(&h, 0);
    let first_spid = first_prompt.agent_prompt_id.clone();
    let notice_pos = first_prompt
        .context
        .flatten()
        .iter()
        .position(|item| {
            text_part(item).map(without_context_time).as_deref()
                == Some(
                    tau_proto::SemanticEnvelope::SessionNotice
                        .render(&notice)
                        .as_str(),
                )
        })
        .expect("background interruption notice in first prompt");
    let user_pos = first_prompt
        .context
        .flatten()
        .iter()
        .position(|item| text_part(item) == Some("after restore"))
        .expect("user prompt in first prompt");
    assert!(notice_pos < user_pos);

    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: first_spid,
        agent_id: first_prompt.agent_id.clone(),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "wait-lost-bg".into(),
            name: ToolName::new("wait"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(vec![(
                CborValue::Text("tool_call_id".to_owned()),
                CborValue::Text("lost-bg".to_owned()),
            )]),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("wait for restored background call");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id.as_str() == "wait-lost-bg"
                && completion_receipt_matches(&result.result, "lost-bg", "error")
    )));

    h.shutdown().expect("shutdown");
}

/// Regression: when an idle conversation has more than one backgrounded call on
/// a disconnected provider, the harness must record every synthetic background
/// error before it dispatches the first internal completion prompt back to the
/// model. Dispatching after the first error would let the follow-up miss later
/// failures from the same disconnect batch.
#[test]
fn disconnect_idle_multi_background_errors_dispatch_prompt_after_batch() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _dead_events = connect_test_tool(&mut h, "conn-bg-idle-disconnect");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-idle-disconnect"),
        scheduled_test_tool_spec("dead_bg_one", tau_proto::BackgroundSupport::Instant),
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-idle-disconnect"),
        scheduled_test_tool_spec("dead_bg_two", tau_proto::BackgroundSupport::Instant),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-bg-idle-disconnect");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: "a-bg-idle".into(),
                name: ToolName::new("dead_bg_one"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "b-bg-idle".into(),
                name: ToolName::new("dead_bg_two"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
        ],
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("background tool response");

    let followup_spid = match &h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .expect("conversation remains live")
        .turn
        .turn_state
    {
        AgentTurnState::AgentThinking { agent_prompt_id } => agent_prompt_id.clone(),
        state => panic!("expected placeholder follow-up prompt, got {state:?}"),
    };
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_provider_response_finished(provider_text_response(
        &followup_spid,
        agent_id,
        "placeholders observed",
    ))
    .expect("finish placeholder follow-up");
    assert!(matches!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("conversation remains live")
            .turn
            .turn_state,
        AgentTurnState::Idle
    ));

    h.handle_disconnect(&crate::test_connection_id("conn-bg-idle-disconnect"));
    let deadline = h
        .next_notification_delivery_deadline()
        .expect("batched completion advice");
    h.process_runtime_deadlines_at(deadline);

    let first_error_seq = event_log_position(&h, |event| {
        matches!(
            event,
            Event::ToolBackgroundError(error) if error.call_id.as_str() == "a-bg-idle"
        )
    })
    .expect("first background error");
    let second_error_seq = event_log_position_after(&h, first_error_seq, |event| {
        matches!(
            event,
            Event::ToolBackgroundError(error) if error.call_id.as_str() == "b-bg-idle"
        )
    })
    .expect("second background error");
    let prompt_after_first_error_seq = event_log_position_after(&h, first_error_seq, |event| {
        matches!(event, Event::AgentPromptCreated(_))
    })
    .expect("background completion follow-up prompt");
    assert!(second_error_seq < prompt_after_first_error_seq);
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSubmitted(submitted)
            if submitted.text == background_completion_prompt(&ToolCallId::from("a-bg-idle"))
                && submitted.internal_kind
                    == Some(tau_proto::InternalPromptKind::BackgroundToolCompletion)
                && !submitted.trusted_internal_spans.is_empty()
    )));

    h.shutdown().expect("shutdown");
}

/// A disconnect batch with foreground and background calls must finish in full
/// before repairing a stale live projection and committing one successor.
#[test]
fn disconnect_mixed_foreground_and_background_errors_dispatch_prompt_after_batch() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let dead_events = connect_test_tool(&mut h, "conn-mixed-disconnect");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-mixed-disconnect"),
        scheduled_test_tool_spec("dead_foreground", tau_proto::BackgroundSupport::Never),
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-mixed-disconnect"),
        scheduled_test_tool_spec("dead_background", tau_proto::BackgroundSupport::Instant),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-mixed-disconnect");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: "a-foreground-disconnect".into(),
                name: ToolName::new("dead_foreground"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "b-background-disconnect".into(),
                name: ToolName::new("dead_background"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
        ],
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("mixed tool response");

    assert_eq!(
        tool_invoke_call_ids(&dead_events),
        vec![
            "a-foreground-disconnect".to_owned(),
            "b-background-disconnect".to_owned(),
        ]
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"b-background-disconnect".into())
    );
    assert!(matches!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("conversation remains live")
            .turn
            .turn_state,
        AgentTurnState::ToolsRunning { .. }
    ));
    let AgentTurnState::ToolsRunning { remaining_calls } = &mut h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("conversation")
        .turn
        .turn_state
    else {
        unreachable!("asserted tools-running state");
    };
    remaining_calls.push("stale-disconnect-projection".into());

    h.handle_disconnect(&crate::test_connection_id("conn-mixed-disconnect"));

    let foreground_error_seq = event_log_position(&h, |event| {
        matches!(
            event,
            Event::ToolError(error) if error.call_id.as_str() == "a-foreground-disconnect"
        )
    })
    .expect("foreground synthetic error");
    let background_error_seq = event_log_position(&h, |event| {
        matches!(
            event,
            Event::ToolBackgroundError(error)
                if error.call_id.as_str() == "b-background-disconnect"
        )
    })
    .expect("background synthetic error");
    let prompt_after_foreground_error_seq =
        event_log_position(&h, |event| matches!(event, Event::AgentPromptCreated(_)))
            .expect("post-disconnect follow-up prompt");
    assert!(foreground_error_seq < prompt_after_foreground_error_seq);
    assert!(background_error_seq < prompt_after_foreground_error_seq);
    let successor = read_nth_prompt_created(&h, 0);
    assert_eq!(
        agent_event_count(&h, |event| matches!(
            event,
            Event::ProviderToolError(error)
                if error.call_id.as_str() == "a-foreground-disconnect"
        )),
        1,
        "disconnect repair must not duplicate the canonical foreground terminal"
    );
    assert_eq!(
        agent_event_count(&h, |event| matches!(
            event,
            Event::AgentInferenceDispatchStarted(started)
                if started.agent_prompt_id == successor.agent_prompt_id
        )),
        1,
        "disconnect repair must commit one durable successor"
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );

    h.shutdown().expect("shutdown");
}

/// The executing provider and subscribed UI must receive the same exact stop
/// even when a configured interceptor drops or retargets it.
#[test]
fn active_inference_stop_survives_interception() {
    use tau_proto::{AgentPromptTerminationReason, UiCancelPrompt};

    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let provider = connect_ready_configured_extension(
        &mut h,
        "worker",
        "worker",
        tau_proto::ClientKind::Provider,
    );
    let editor = connect_test_client(&mut h, "editor", tau_proto::ClientKind::Ui);
    h.provider_runtime
        .model_routes
        .insert("test/model".into(), crate::test_connection_id("worker"));
    let selector = EventSelector::Exact(tau_proto::EventName::UI_CANCEL_PROMPT);
    for name in ["worker", "editor"] {
        h.complete_subscription(
            &crate::test_connection_id(name),
            vec![],
            vec![selector.clone()],
        )
        .expect("subscribe");
    }
    let _interceptor = connect_test_tool(&mut h, "interceptor");
    h.handle_extension_event(
        "interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![selector],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register interceptor");
    let request = UiCancelPrompt {
        session_id: h.session_runtime.current_session_id.clone(),
        target_agent_id: Some(durable_agent_id_for_conversation(&h, &cid)),
        agent_prompt_id: None,
    };
    let reply = |h: &mut Harness, action| {
        h.handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
        )
        .expect("settle stop");
    };
    let retargeted = Event::UiCancelPrompt(UiCancelPrompt {
        agent_prompt_id: Some(test_agent_prompt_id("other-prompt")),
        ..request.clone()
    });
    let mut expected = Vec::new();
    for action in [
        InterceptAction::Drop,
        InterceptAction::Pass(Some(Box::new(retargeted.clone()))),
    ] {
        append_user_message_via_event(&mut h, "s1", "start inference");
        let prompt = h.send_prompt_to_agent("s1");
        assert_eq!(
            h.provider_runtime.pending_prompts.get(&prompt),
            Some(&crate::test_connection_id("worker"))
        );
        h.handle_cancel_prompt(&crate::test_connection_id("editor"), &request);
        let stop = Event::UiCancelPrompt(UiCancelPrompt {
            agent_prompt_id: Some(prompt.clone()),
            ..request.clone()
        });
        assert_eq!(
            h.runtime_io
                .publication
                .pending_intercept
                .as_ref()
                .expect("parked stop")
                .event,
            stop
        );
        reply(&mut h, action);
        assert!(event_log_contains_any_source(
            &h,
            |e| matches!(e, Event::AgentPromptTerminated(t) if t.agent_prompt_id == prompt && t.reason == AgentPromptTerminationReason::Canceled)
        ));
        expected.push(stop);
    }
    // The wire type is shared with unrelated cancellation paths. Their
    // publications remain droppable.
    h.publish_event(None, retargeted);
    reply(&mut h, InterceptAction::Drop);
    for sink in [provider, editor] {
        let frames = sink.lock().expect("subscriber");
        let stops: Vec<_> = frames
            .iter()
            .filter_map(|frame| peel_inner_event(&frame.frame))
            .filter(|event| matches!(event, Event::UiCancelPrompt(_)))
            .cloned()
            .collect();
        assert_eq!(stops, expected);
    }
}

/// Cancellation of exact ordinary inference releases its runtime checkpoint,
/// emits one transient terminal, and discards a later provider response.
#[test]
fn cancel_while_thinking_terminates_prompt_and_drops_late_response() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-cancel-thinking");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("conversation")
        .dispatch
        .in_flight_prompt = Some(spid.clone());
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("conversation")
        .dispatch
        .activation_dispatch = path_crate_agent::ActivationDispatchState::DispatchUncertain {
        owner: path_crate_agent::InferenceCheckpointOwner::Inference,
        agent_prompt_id: spid.clone(),
        through: tau_proto::AgentHead::Root,
        model: Some("test/model".into()),
        operation: Some(tau_proto::PromptOperation::Inference),
        activation_cut: Some(tau_proto::AgentHead::Root),
    };
    let target_agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&target_agent_id)),
            agent_prompt_id: None,
        },
    );

    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::Idle
    ));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .in_flight_prompt
            .is_none()
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_none()
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .activation_dispatch,
        crate::agent::ActivationDispatchState::None
    ));
    assert!(h.prompt_coordination.canceled_prompts.contains(&spid));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptTerminated(terminated)
            if terminated.agent_prompt_id == spid
                && terminated.reason == tau_proto::AgentPromptTerminationReason::Canceled
    )));
    let response_count_before = event_log_events(&h)
        .into_iter()
        .filter(|event| matches!(event, Event::ProviderResponseFinished(_)))
        .count();

    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        agent_prompt_id: spid.clone(),
        agent_id: crate::parse_agent_id(&target_agent_id),
        output_items: vec![ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::Assistant,
            content: vec![ContentPart::Text {
                text: "(cancelled by harness)".to_owned(),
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
        provider_attempt: Default::default(),
        usage: Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 1_000_000,
            ..tau_proto::ProviderTokenUsage::default()
        }),
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("late canceled response should be ignored");

    let response_count_after = event_log_events(&h)
        .into_iter()
        .filter(|event| matches!(event, Event::ProviderResponseFinished(_)))
        .count();
    assert_eq!(response_count_after, response_count_before);
    assert!(!h.prompt_coordination.canceled_prompts.contains(&spid));
    assert_eq!(
        h.agent_stats_snapshot(&cid)
            .expect("agent stats")
            .estimated_api_cost,
        tau_proto::EstimatedApiCost::default(),
        "a late canceled terminal must not charge the agent"
    );

    h.shutdown().expect("shutdown");
}

#[test]
fn background_notification_suppression_keeps_error_event_but_skips_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _ = connect_ready_configured_extension(
        &mut h,
        "conn-fail",
        "configured-conn-fail",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-fail"),
        ToolSpec {
            exec_signature: None,
            cancellable: true,
            provider_scope: None,
            name: ToolName::new("fail"),
            model_visible_name: None,
            description: None,
            parameters: None,
            tool_type: tau_proto::ToolType::Function,
            format: None,
            tags: Vec::new(),
            enabled_by_default: true,
            background_support: Some(tau_proto::BackgroundSupport::Instant),
            examples: Vec::new(),
        },
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-bg-error");
    seed_agent_thinking(&mut h, &cid, "sp-bg-error");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    h.publish_for_agent(
        &cid,
        Event::UiPromptSubmitted(UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "run fail".to_owned(),
            agent_id: tau_proto::AgentId::parse("agent").expect("agent id"),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        }),
    );
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "fail-call".into(),
            name: ToolName::new("fail"),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("background tool call");

    h.suppress_background_completion_prompt(&cid, "fail-call".into());
    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-fail"),
        Event::ToolErrorReported(tau_proto::ToolError {
            captured_output: None,
            presentation: Default::default(),
            call_id: "fail-call".into(),
            tool_name: ToolName::new("fail"),
            tool_type: tau_proto::ToolType::Function,
            message: "late failure".to_owned(),
            details: None,
            originator: tau_proto::PromptOriginator::User,

            display: None,
        }),
    )
    .expect("late tool error");

    assert!(event_log_contains(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::ToolBackgroundError(error)
                if error.call_id.as_str() == "fail-call" && error.message == "late failure"
        )
    ));
    assert!(!event_log_contains(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::ToolError(error) if error.call_id.as_str() == "fail-call"
        )
    ));
    let conv = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .expect("conversation remains live");
    assert!(
        conv.dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&"fail-call".into()))
    );

    h.shutdown().expect("shutdown");
}

/// If a wait is interrupted before the background call finishes, unsuppressing
/// first should let the later completion queue the normal internal prompt.
#[test]
fn background_notification_unsuppress_before_completion_allows_later_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "bg-unsuppress-before".into();

    h.suppress_background_completion_prompt(&cid, call_id.clone());
    h.unsuppress_background_completion_prompt(&cid, call_id.clone());

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("default conversation remains live")
        .turn
        .turn_state = AgentTurnState::ToolsRunning {
        remaining_calls: Vec::new().into(),
    };
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(call_id.clone(), cid.clone());
    h.queue_background_completion_prompt(&cid, &call_id);

    let conv = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .expect("default conversation remains live");
    assert!(conv.dispatch.pending_prompts.iter().any(|prompt| {
        prompt.text == background_completion_prompt(&call_id) && prompt.is_internal()
    }));

    h.shutdown().expect("shutdown");
}

/// If the real background completion arrives while suppressed, unsuppressing
/// later should restore the completion prompt from the recorded target map.
#[test]
fn background_notification_unsuppress_after_suppressed_completion_queues_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "bg-unsuppress-after".into();

    h.suppress_background_completion_prompt(&cid, call_id.clone());
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(call_id.clone(), cid.clone());
    h.queue_background_completion_prompt(&cid, &call_id);
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("default conversation remains live")
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&call_id))
    );

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("default conversation remains live")
        .turn
        .turn_state = AgentTurnState::ToolsRunning {
        remaining_calls: Vec::new().into(),
    };
    h.unsuppress_background_completion_prompt(&cid, call_id.clone());

    let conv = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .expect("default conversation remains live");
    assert!(conv.dispatch.pending_prompts.iter().any(|prompt| {
        prompt.text == background_completion_prompt(&call_id) && prompt.is_internal()
    }));

    h.shutdown().expect("shutdown");
}

/// Completed background calls remain in the target map so repeated wait cycles
/// can remove and then re-add the queued internal completion prompt.
#[test]
fn background_notification_repeated_suppress_unsuppress_after_completion_requeues_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "bg-repeat".into();

    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(call_id.clone(), cid.clone());
    h.queue_background_completion_prompt(&cid, &call_id);
    h.suppress_background_completion_prompt(&cid, call_id.clone());
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("default conversation remains live")
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&call_id))
    );

    h.unsuppress_background_completion_prompt(&cid, call_id.clone());
    h.suppress_background_completion_prompt(&cid, call_id.clone());
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("default conversation remains live")
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&call_id))
    );

    h.unsuppress_background_completion_prompt(&cid, call_id.clone());
    let conv = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&cid)
        .expect("default conversation remains live");
    let prompt_count = conv
        .dispatch
        .pending_prompts
        .iter()
        .filter(|prompt| prompt.text == background_completion_prompt(&call_id))
        .count();
    assert_eq!(prompt_count, 1);

    h.shutdown().expect("shutdown");
}

/// Suppression can arrive after a background completion prompt was queued but
/// before the agent saw it; in that case the queued internal prompt is removed.
#[test]
fn background_notification_suppression_removes_queued_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "bg".into();

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("default conversation exists")
        .dispatch
        .pending_prompts
        .push_back(PendingPrompt::internal(background_completion_prompt(
            &call_id,
        )));
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("default conversation exists")
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| prompt.text == background_completion_prompt(&call_id))
    );

    h.suppress_background_completion_prompt(&cid, call_id.clone());
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .expect("default conversation exists")
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&call_id))
    );

    h.shutdown().expect("shutdown");
}

/// Wait UI names come from owner-scoped source tracking, not start-event
/// broadcasts to unrelated internal handlers. Completion retains the name even
/// after pending routing is gone, without exposing it to another agent.
#[test]
fn wait_target_display_name_survives_background_completion() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let connection = crate::test_connection_id("conn-wait-name");
    let _events = connect_ready_configured_extension(
        &mut h,
        connection.as_str(),
        "configured-wait-name",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &connection,
        instant_background_test_tool_spec("shell_command"),
    );
    let cid = ensure_test_user_agent(&mut h);
    let target: ToolCallId = "wait-name-source".into();
    start_background_tool_and_finish_placeholder_turn(
        &mut h,
        &cid,
        target.as_str(),
        "shell_command",
    );
    let other = AgentId::parse("other-agent").expect("agent id");
    for completed in [false, true] {
        if completed {
            h.handle_extension_event_inner(
                &connection,
                Event::ToolResultReported(final_tool_result(
                    target.as_str(),
                    "shell_command",
                    "done",
                )),
            )
            .expect("background completion");
            assert!(
                !h.tool_routing
                    .tool_runtime
                    .pending_tools
                    .contains_key(&target)
            );
        }
        let host = crate::InternalToolHost::new(&mut h);
        assert_eq!(
            host.wait_target_tool_name(&cid, &target),
            Some(ToolName::new("shell_command"))
        );
        assert_eq!(host.wait_target_tool_name(&other, &target), None);
        assert_eq!(host.wait_target_tool_name(&cid, &"unknown".into()), None);
    }
    h.shutdown().expect("shutdown");
}

/// A no-arg wait that is already blocked when its background call completes
/// must consume the result and suppress the normal internal completion prompt.
#[test]
fn no_arg_wait_before_background_completion_suppresses_completion_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _tool_events = connect_ready_configured_extension(
        &mut h,
        "conn-bg-any-before",
        "configured-conn-bg-any-before",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-any-before"),
        instant_background_test_tool_spec("slow_any_before"),
    );

    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "bg-any-before".into();
    start_background_tool_and_finish_placeholder_turn(
        &mut h,
        &cid,
        call_id.as_str(),
        "slow_any_before",
    );

    let wait_call = wait_no_args_call("wait-any-before");
    h.handle_wait_tool_call(&cid, &wait_call, ToolName::new("wait"))
        .expect("start no-arg wait");
    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-bg-any-before"),
        Event::ToolResultReported(final_tool_result(
            call_id.as_str(),
            "slow_any_before",
            "background done",
        )),
    )
    .expect("background result");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id.as_str() == "wait-any-before"
                && completion_receipt_matches(&result.result, call_id.as_str(), "completed")
    )));
    let completion_prompt = background_completion_prompt(&call_id);
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSteered(steered) if steered.text == completion_prompt
    )));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != completion_prompt)
    );

    h.shutdown().expect("shutdown");
}

/// A completion notice must state that its result remains queued, and
/// `wait({})` must return that retained result while removing the notice.
#[test]
fn no_arg_wait_after_background_completion_removes_queued_completion_prompt() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "bg-any-after".into();

    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(call_id.clone(), cid.clone());
    h.record_wait_tool_call_ref(
        &cid,
        call_id.clone(),
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([61; 16]),
            item_index: 0,
        },
    );
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: call_id.clone(),
            tool_name: ToolName::new("slow_any_after"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("already done".to_owned()),
            originator: tau_proto::PromptOriginator::User,

            display: None,
        },
        Some(tau_proto::ObservationId::random()),
    );
    seed_tools_running(&mut h, &cid, Vec::new());
    h.queue_background_completion_prompt(&cid, &call_id);
    let completion_prompt = background_completion_prompt(&call_id);
    assert_eq!(completion_prompt, "call_id: bg-any-after\nstatus: terminal");
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| prompt.text == completion_prompt && prompt.is_internal())
    );

    let wait_call = wait_no_args_call("wait-any-after");
    h.handle_wait_tool_call(&cid, &wait_call, ToolName::new("wait"))
        .expect("consume queued completion");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id.as_str() == "wait-any-after"
                && completion_receipt_matches(&result.result, call_id.as_str(), "completed")
    )));
    assert!(
        h.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .contains(&(cid.clone(), call_id.clone()))
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != completion_prompt)
    );

    h.shutdown().expect("shutdown");
}

/// A transferred control notice and a racing wait do not duplicate source
/// output.
#[test]
fn wait_after_notice_publication_transfer_remains_receipt_only() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "bg-after-preview-transfer".into();
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(call_id.clone(), cid.clone());
    h.record_wait_tool_call_ref(
        &cid,
        call_id.clone(),
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([81; 16]),
            item_index: 0,
        },
    );
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: call_id.clone(),
            tool_name: ToolName::new("slow_after_transfer"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("canonical output".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([82; 16])),
    );
    h.queue_background_completion_prompt_without_advancing(&cid, &call_id);

    let mut transferred = h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .pending_prompts
        .drain(..)
        .collect::<Vec<_>>();
    h.materialize_background_completion_notices(&mut transferred);
    assert_eq!(transferred.len(), 1);
    assert!(transferred[0].text.contains("bg-after-preview-transfer"));
    assert!(!transferred[0].text.contains("canonical output"));

    let wait_call = wait_no_args_call("wait-after-preview-transfer");
    h.handle_wait_tool_call(&cid, &wait_call, ToolName::new("wait"))
        .expect("consume retained completion after transfer");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id == wait_call.id
                && cbor_map_text(&result.result, "cause")
                    == Some(call_id.as_str())
                && cbor_map_text(&result.result, "outcome") == Some("completed")
                && cbor_map_text(&result.result, "output").is_none()
    )));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );

    h.shutdown().expect("shutdown");
}

/// Passive completion notices retain control identity, never source payload.
#[test]
fn passive_completion_notices_do_not_copy_payload_into_provider_context() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    for (index, fill) in [(0_u8, 'a'), (1_u8, 'b')] {
        let call_id = ToolCallId::from(format!("passive-budget-{index}"));
        let call_ref = tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([90 + index; 16]),
            item_index: 0,
        };
        let terminal = tau_proto::ObservationId::from_bytes([100 + index; 16]);
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .insert(call_id.clone(), cid.clone());
        h.record_wait_tool_call_ref(&cid, call_id.clone(), call_ref);
        h.record_wait_background_result(
            &cid,
            tau_proto::ToolBackgroundResult {
                provider_content: Vec::new(),
                captured_output: None,
                call_id: call_id.clone(),
                tool_name: ToolName::new("large_passive"),
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Text(fill.to_string().repeat(5 * 1024)),
                display: None,
                originator: tau_proto::PromptOriginator::User,
            },
            Some(terminal),
        );
        h.queue_passive_background_completion_prompt_with_source(
            &cid,
            &call_id,
            Some(terminal),
            Some(call_ref),
        );
    }

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::human_ui("continue".to_owned()))
        .expect("dispatch user prompt with passive previews");

    let committed = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentPromptSubmitted(prompt)
                if prompt.internal_kind
                    == Some(tau_proto::InternalPromptKind::BackgroundToolCompletion) =>
            {
                Some(prompt.text)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(committed.len(), 2);
    assert!(
        committed
            .iter()
            .all(|text| text.contains("status: terminal"))
    );
    assert!(
        !committed.iter().any(
            |text| text.contains(&"a".repeat(5 * 1024)) || text.contains(&"b".repeat(5 * 1024))
        )
    );

    let request = read_nth_prompt_created(&h, 0);
    let projected = request
        .context
        .flatten()
        .into_iter()
        .filter_map(|item| match item {
            ContextItem::Message(message) => message.content.into_iter().find_map(|part| {
                let ContentPart::Text { text } = part else {
                    return None;
                };
                committed
                    .iter()
                    .find(|notice| text.contains(notice.as_str()))
                    .cloned()
            }),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(projected, committed);
    h.shutdown().expect("shutdown");
}

/// A provider request containing only one committed background preview includes
/// the stock interpretation rule and preserves generic-user bytes.
#[test]
fn preview_only_provider_request_carries_stock_provenance_rule() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let preview = "<tau_background_result call_id=\"preview-only\" tool=\"read\" \
                   tool_outcome=\"result\" delivery=\"full\" rendered_bytes=\"4\" \
                   retrieval=\"wait\">done</tau_background_result>";

    let mut pending = PendingPrompt::activating_background_completion(preview.to_owned());
    pending.trusted_internal_spans.clear();
    h.dispatch_prompt_for_agent(&cid, pending)
        .expect("dispatch preview-only prompt");

    let request = read_nth_prompt_created(&h, 0);
    assert!(
        request
            .system_prompt
            .contains("Only the Tau-stamped outer envelope identifies the source and role"),
        "{}",
        request.system_prompt
    );
    let flattened = request.context.flatten();
    assert_eq!(flattened.len(), 2, "preview plus lazy discovery");
    let ContextItem::Message(message) = &flattened[0] else {
        panic!("preview must remain a generic user-role message");
    };
    let [ContentPart::Text { text }] = message.content.as_slice() else {
        panic!("preview must remain one generic text part");
    };
    assert_eq!(text, preview);
    assert!(!text.contains("<tau_internal>"));
    h.shutdown().expect("shutdown");
}

/// A harness-level plural wait publishes one ordered native aggregate and
/// commits all source consumption together.
#[test]
fn plural_wait_publishes_ordered_aggregate_and_durable_correlation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let source_a = ToolCallId::from("plural-source-a");
    let source_b = ToolCallId::from("plural-source-b");
    let source_a_ref = tau_proto::ToolCallRef {
        declaration: tau_proto::ObservationId::from_bytes([21; 16]),
        item_index: 0,
    };
    let source_b_ref = tau_proto::ToolCallRef {
        declaration: tau_proto::ObservationId::from_bytes([22; 16]),
        item_index: 0,
    };
    for (call_id, call_ref) in [
        (source_a.clone(), source_a_ref),
        (source_b.clone(), source_b_ref),
    ] {
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        h.tool_routing.tool_runtime.pending_tools.insert(
            call_id.clone(),
            PendingTool {
                cancellable: true,
                name: ToolName::new("slow"),
                internal_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
        h.record_wait_tool_call_ref(&cid, call_id.clone(), call_ref);
        h.record_wait_tool_request(&call_id);
    }
    let terminal_a = tau_proto::ObservationId::from_bytes([31; 16]);
    let terminal_b = tau_proto::ObservationId::from_bytes([32; 16]);
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: source_a.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Map(vec![(
                CborValue::Text("typed".to_owned()),
                CborValue::Array(vec![CborValue::Integer(7.into())]),
            )]),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(terminal_a),
    );
    h.record_wait_background_error(
        &cid,
        tau_proto::ToolBackgroundError {
            restart_repair: false,
            outcome: Default::default(),
            captured_output: None,
            call_id: source_b.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            message: "synthetic failure".to_owned(),
            details: Some(CborValue::Bool(true)),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(terminal_b),
        BackgroundErrorOutcome::Error,
    );

    let wait_ref = tau_proto::ToolCallRef {
        declaration: tau_proto::ObservationId::from_bytes([23; 16]),
        item_index: 0,
    };
    let wait = AgentToolCall {
        call_ref: Some(wait_ref),
        id: "plural-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(vec![
                CborValue::Text(source_b.to_string()),
                CborValue::Text(source_a.to_string()),
            ]),
        )]),
    };
    seed_tools_running(&mut h, &cid, vec![wait.id.clone()]);
    h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
        .expect("plural wait");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id == wait.id
                && matches!(&result.result, CborValue::Map(root)
                    if matches!(&root[0].1, CborValue::Array(members)
                        if completion_receipt_matches(&members[0], source_b.as_str(), "error")
                            && completion_receipt_matches(&members[1], source_a.as_str(), "completed")))
    )));
    h.shutdown().expect("shutdown");
}

/// Completing the final member through canonical publication must not queue a
/// stale notice after its synchronous plural-wait terminal consumes both
/// outputs.
#[test]
fn plural_wait_final_background_member_does_not_recreate_completion_notice() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let sources = [
        ToolCallId::from("plural-final-first"),
        ToolCallId::from("plural-final-last"),
    ];
    seed_assistant_tool_round(
        &mut h,
        &cid,
        &[
            (sources[0].as_str(), "slow"),
            (sources[1].as_str(), "slow"),
            ("plural-final-wait", "wait"),
        ],
    );
    for call_id in &sources {
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        h.tool_routing.tool_runtime.pending_tools.insert(
            call_id.clone(),
            PendingTool {
                cancellable: true,
                name: ToolName::new("slow"),
                internal_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
        let call_ref = h
            .persisted_tool_call_ref(&cid, call_id)
            .expect("source ref");
        h.record_wait_tool_call_ref(&cid, call_id.clone(), call_ref);
        h.record_wait_tool_request(call_id);
    }
    let mut wait = AgentToolCall {
        call_ref: None,
        id: "plural-final-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(
                sources
                    .iter()
                    .map(|id| CborValue::Text(id.to_string()))
                    .collect(),
            ),
        )]),
    };
    seed_tools_running(&mut h, &cid, vec![wait.id.clone()]);
    wait.call_ref = h.persisted_tool_call_ref(&cid, &wait.id);
    assert!(
        wait.call_ref.is_some(),
        "wait declaration must be canonical"
    );
    h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
        .expect("pending plural wait");
    for call_id in &sources {
        h.handle_background_tool_result(
            &crate::test_connection_id("conn-slow"),
            ToolResult {
                captured_output: None,
                presentation: Default::default(),
                call_id: call_id.clone(),
                tool_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Text(call_id.to_string()),
                provider_content: Vec::new(),
                kind: tau_proto::ToolResultKind::Final,
                originator: tau_proto::PromptOriginator::User,
                display: None,
            },
        );
    }
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ProviderToolResult(result)
            if result.call_id == wait.id
                && matches!(&result.result, CborValue::Map(root)
                    if matches!(&root[0].1, CborValue::Array(members)
                        if members.len() == 2
                            && cbor_map_text(&members[0], "cause")
                                == Some(sources[0].as_str())
                            && cbor_map_text(&members[1], "cause")
                                == Some(sources[1].as_str())))
    )));
    for call_id in &sources {
        assert!(!h.wait_completion_is_retained_for_test(&cid, call_id));
        assert!(
            !h.tool_routing
                .tool_runtime
                .background_completion_targets
                .contains_key(call_id)
        );
        let notice = background_completion_prompt(call_id);
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .iter()
                .all(|prompt| prompt.text != notice)
        );
        assert!(!event_log_contains_any_source(&h, |event| matches!(
            event,
            Event::AgentPromptSteered(prompt) if prompt.text == notice
        )));
    }
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentActivationQueued(activation)
            if activation.kind == tau_proto::ActivationKind::BackgroundCompletion
    )));
    h.shutdown().expect("shutdown");
}

/// A rejected plural aggregate append retains its exact terminal and source
/// transaction for retry. A different terminal observation for the same display
/// ID cannot commit the settlement.
#[test]
fn plural_wait_terminal_append_retries_before_atomic_consumption() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let source = ToolCallId::from("plural-retry-source");
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(source.clone(), cid.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        source.clone(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("slow"),
            internal_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.record_wait_tool_call_ref(
        &cid,
        source.clone(),
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([51; 16]),
            item_index: 0,
        },
    );
    h.record_wait_tool_request(&source);
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: source.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("retry payload".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([52; 16])),
    );
    let mut wait = AgentToolCall {
        call_ref: None,
        id: "plural-retry-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(vec![CborValue::Text(source.to_string())]),
        )]),
    };
    seed_assistant_tool_round(&mut h, &cid, &[(wait.id.as_str(), "wait")]);
    wait.call_ref = h.persisted_tool_call_ref(&cid, &wait.id);
    assert!(wait.call_ref.is_some());
    let _interceptor = connect_test_tool(&mut h, "plural-retry-interceptor");
    h.handle_extension_event(
        "plural-retry-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_TOOL_RESULT,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register plural terminal interceptor");
    h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
        .expect("plural wait");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "plural-retry-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("reject plural terminal append");

    assert!(
        !h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("agent records")
            .iter()
            .any(|record| matches!(
                &record.event,
                Event::ProviderToolResult(result) if result.call_id == wait.id
            ))
    );
    assert!(h.wait_completion_is_retained_for_test(&cid, &source));
    let expected_terminal = h.tool_routing.tool_runtime.pending_wait_settlements[&wait.id]
        .wait_terminal
        .expect("exact retained terminal");
    assert!(
        h.tool_routing
            .tool_runtime
            .take_wait_settlement_for_terminal(
                &wait.id,
                tau_proto::ObservationId::from_bytes([54; 16]),
            )
            .is_none(),
        "stale terminal identity must not consume the settlement"
    );
    assert_eq!(
        h.tool_routing.tool_runtime.pending_wait_settlements[&wait.id].wait_terminal,
        Some(expected_terminal)
    );

    h.retry_pending_agent_publish_completion(&cid);
    assert_eq!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("agent records")
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderToolResult(result) if result.call_id == wait.id
            ))
            .count(),
        1
    );
    assert!(!h.wait_completion_is_retained_for_test(&cid, &source));
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_wait_settlements
            .contains_key(&wait.id)
    );
    h.shutdown().expect("shutdown");
}

/// Cancelling an active plural wait releases every harness-level notice
/// suppression, restores only the queued completed-source notice, and consumes
/// no source terminal.
#[test]
fn plural_wait_call_cancellation_restores_notice_without_consuming_source() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let completed = ToolCallId::from("plural-cancel-completed");
    let running = ToolCallId::from("plural-cancel-running");
    for (index, call_id) in [&completed, &running].into_iter().enumerate() {
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        h.tool_routing.tool_runtime.pending_tools.insert(
            call_id.clone(),
            PendingTool {
                cancellable: true,
                name: ToolName::new("slow"),
                internal_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
        h.record_wait_tool_call_ref(
            &cid,
            call_id.clone(),
            tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes(
                    [u8::try_from(61 + index).expect("small index"); 16],
                ),
                item_index: 0,
            },
        );
        h.record_wait_tool_request(call_id);
    }
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: completed.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("completed payload".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([63; 16])),
    );
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(completed.clone(), cid.clone());
    h.queue_background_completion_prompt_without_advancing(&cid, &completed);
    let notice = background_completion_prompt(&completed);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| prompt.text == notice)
    );

    let wait = AgentToolCall {
        call_ref: Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([64; 16]),
            item_index: 0,
        }),
        id: "plural-cancel-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(vec![
                CborValue::Text(completed.to_string()),
                CborValue::Text(running.to_string()),
            ]),
        )]),
    };
    seed_tools_running(&mut h, &cid, vec![wait.id.clone()]);
    h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
        .expect("active plural wait");
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != notice)
    );

    h.record_wait_tool_cancelled(
        &cid,
        &HashSet::from([wait.id.clone()]),
        Some((&wait.id, tau_proto::ObservationId::from_bytes([65; 16]))),
    );
    assert!(h.wait_completion_is_retained_for_test(&cid, &completed));
    assert!(
        !h.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .contains(&(cid.clone(), completed.clone()))
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .contains(&(cid.clone(), running.clone()))
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .filter(|prompt| prompt.text == notice)
            .count(),
        1
    );
    h.shutdown().expect("shutdown");
}

/// Consuming a released old generation after display-ID reuse must not suppress
/// the newer generation's queued completion notice.
#[test]
fn plural_wait_old_generation_delivery_preserves_reused_notice() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let reused = ToolCallId::from("plural-reused-notice");
    let other = ToolCallId::from("plural-reused-other");
    for (index, call_id) in [&reused, &other].into_iter().enumerate() {
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        h.tool_routing.tool_runtime.pending_tools.insert(
            call_id.clone(),
            PendingTool {
                cancellable: true,
                name: ToolName::new("slow"),
                internal_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
        h.record_wait_tool_call_ref(
            &cid,
            call_id.clone(),
            tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes(
                    [u8::try_from(71 + index).expect("small index"); 16],
                ),
                item_index: 0,
            },
        );
        h.record_wait_tool_request(call_id);
    }
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: reused.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("old generation".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([73; 16])),
    );
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(reused.clone(), cid.clone());
    h.queue_passive_background_completion_prompt(&cid, &reused);

    let plural = AgentToolCall {
        call_ref: Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([74; 16]),
            item_index: 0,
        }),
        id: "plural-reused-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(vec![
                CborValue::Text(reused.to_string()),
                CborValue::Text(other.to_string()),
            ]),
        )]),
    };
    seed_tools_running(&mut h, &cid, vec![plural.id.clone()]);
    h.handle_wait_tool_call(&cid, &plural, ToolName::new("wait"))
        .expect("active plural wait");

    h.record_wait_tool_call_ref(
        &cid,
        reused.clone(),
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([75; 16]),
            item_index: 0,
        },
    );
    h.record_wait_tool_request(&reused);
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: reused.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("new generation".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([76; 16])),
    );
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(reused.clone(), cid.clone());
    h.queue_passive_background_completion_prompt(&cid, &reused);
    let notice = background_completion_prompt(&reused);
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| prompt.text == notice)
    );

    h.activate_waits_for(&cid, tau_proto::ObservationId::from_bytes([77; 16]));
    assert_eq!(
        agent_event_count(&h, |event| {
            matches!(
                event,
                Event::AgentActivationQueued(activation)
                    if activation.kind == tau_proto::ActivationKind::BackgroundCompletion
                        && activation.source_call
                            == Some(tau_proto::ToolCallRef {
                                declaration: tau_proto::ObservationId::from_bytes([71; 16]),
                                item_index: 0,
                            })
                        && activation.source_observation
                            == Some(tau_proto::ObservationId::from_bytes([73; 16]))
            )
        }),
        0,
        "restoring a passive completion must not activate the owner"
    );
    assert_passive_member(
        &h,
        &cid,
        &reused,
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([71; 16]),
            item_index: 0,
        },
        tau_proto::ObservationId::from_bytes([73; 16]),
    );
    h.record_wait_tool_result(
        &final_tool_result(other.as_str(), "slow", "done"),
        Some(tau_proto::ObservationId::random()),
    );
    let bare = AgentToolCall {
        call_ref: Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([78; 16]),
            item_index: 0,
        }),
        id: "plural-reused-bare".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(Vec::new()),
    };
    seed_tools_running(&mut h, &cid, vec![bare.id.clone()]);
    h.handle_wait_tool_call(&cid, &bare, ToolName::new("wait"))
        .expect("consume old generation");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .filter(|prompt| prompt.text == notice)
            .count(),
        1,
        "old-generation delivery must leave exactly one reused-generation notice queued"
    );
    assert!(h.wait_completion_is_retained_for_test(&cid, &reused));
    h.shutdown().expect("shutdown");
}

/// The old receipt must not short-circuit a join on a running generation
/// with the same ID. It remains collectible when the join has settled.
#[test]
fn bare_wait_joins_running_generation_before_collecting_released_receipt() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let reused = ToolCallId::from("plural-reused-running");
    let other = ToolCallId::from("plural-reused-running-other");
    for (index, call_id) in [&reused, &other].into_iter().enumerate() {
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        h.tool_routing.tool_runtime.pending_tools.insert(
            call_id.clone(),
            PendingTool {
                cancellable: true,
                name: ToolName::new("slow"),
                internal_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
        h.record_wait_tool_call_ref(
            &cid,
            call_id.clone(),
            tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes(
                    [u8::try_from(81 + index).expect("small index"); 16],
                ),
                item_index: 0,
            },
        );
        h.record_wait_tool_request(call_id);
    }
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: reused.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("old generation".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([83; 16])),
    );
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(reused.clone(), cid.clone());
    h.queue_passive_background_completion_prompt(&cid, &reused);
    let plural = AgentToolCall {
        call_ref: Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([84; 16]),
            item_index: 0,
        }),
        id: "plural-reused-running-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(vec![
                CborValue::Text(reused.to_string()),
                CborValue::Text(other.to_string()),
            ]),
        )]),
    };
    seed_tools_running(&mut h, &cid, vec![plural.id.clone()]);
    h.handle_wait_tool_call(&cid, &plural, ToolName::new("wait"))
        .expect("active plural wait");
    h.record_wait_tool_call_ref(
        &cid,
        reused.clone(),
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([85; 16]),
            item_index: 0,
        },
    );
    h.record_wait_tool_request(&reused);
    h.activate_waits_for(&cid, tau_proto::ObservationId::from_bytes([86; 16]));
    h.record_wait_tool_result(
        &final_tool_result(other.as_str(), "slow", "done"),
        Some(tau_proto::ObservationId::random()),
    );
    let mut placeholder = final_tool_result(reused.as_str(), "slow", "running");
    placeholder.kind = tau_proto::ToolResultKind::BackgroundPlaceholder;
    h.record_wait_tool_result(&placeholder, Some(tau_proto::ObservationId::random()));

    let notice = background_completion_prompt(&reused);
    // Keep the restored notice pending rather than letting this synthetic test
    // harness materialize it as a provider prompt before the bare wait runs.
    h.queue_passive_background_completion_prompt_with_source(
        &cid,
        &reused,
        Some(tau_proto::ObservationId::from_bytes([83; 16])),
        Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([81; 16]),
            item_index: 0,
        }),
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .filter(|prompt| prompt.text == notice)
            .count(),
        1,
        "interruption restores the old undelivered notice once"
    );
    let bare = AgentToolCall {
        call_ref: Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([87; 16]),
            item_index: 0,
        }),
        id: "plural-reused-running-bare".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(Vec::new()),
    };
    seed_tools_running(&mut h, &cid, vec![bare.id.clone()]);
    h.handle_wait_tool_call(&cid, &bare, ToolName::new("wait"))
        .expect("join running generation");
    assert_eq!(
        h.installed_notification_wait_kind(&cid),
        Some(crate::harness::subagents_tool::InstalledWaitKind::Any)
    );

    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: reused.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("new generation".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([88; 16])),
    );
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(result) if result.call_id == bare.id
            && matches!(&result.result, CborValue::Map(root)
                if matches!(&root[0].1, CborValue::Array(members)
                    if members.len() == 1 && completion_receipt_matches(&members[0], reused.as_str(), "completed")))
    )));
    let collect = wait_no_args_call("collect-old");
    seed_tools_running(&mut h, &cid, vec![collect.id.clone()]);
    h.handle_wait_tool_call(&cid, &collect, ToolName::new("wait"))
        .expect("collect released generation");
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(result) if result.call_id == collect.id
            && completion_receipt_matches(&result.result, reused.as_str(), "completed")
    )));
    h.shutdown().expect("shutdown");
}

/// One generic notice represents every released completion with the same
/// display ID. FIFO delivery removes it only after the last released
/// generation.
#[test]
fn plural_wait_multi_generation_delivery_preserves_notice_until_last_release() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let reused = ToolCallId::from("plural-multi-reused");
    let first_other = ToolCallId::from("plural-multi-first-other");
    let second_other = ToolCallId::from("plural-multi-second-other");
    for (index, call_id) in [&reused, &first_other, &second_other]
        .into_iter()
        .enumerate()
    {
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), cid.clone());
        h.tool_routing.tool_runtime.pending_tools.insert(
            call_id.clone(),
            PendingTool {
                cancellable: true,
                name: ToolName::new("slow"),
                internal_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
        h.record_wait_tool_call_ref(
            &cid,
            call_id.clone(),
            tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes(
                    [u8::try_from(91 + index).expect("small index"); 16],
                ),
                item_index: 0,
            },
        );
        h.record_wait_tool_request(call_id);
    }
    let notice = background_completion_prompt(&reused);
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: reused.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("generation one".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([94; 16])),
    );
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(reused.clone(), cid.clone());
    h.queue_passive_background_completion_prompt(&cid, &reused);

    let first_plural = AgentToolCall {
        call_ref: Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([95; 16]),
            item_index: 0,
        }),
        id: "plural-multi-first-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(vec![
                CborValue::Text(reused.to_string()),
                CborValue::Text(first_other.to_string()),
            ]),
        )]),
    };
    seed_tools_running(&mut h, &cid, vec![first_plural.id.clone()]);
    h.handle_wait_tool_call(&cid, &first_plural, ToolName::new("wait"))
        .expect("first plural wait");

    h.record_wait_tool_call_ref(
        &cid,
        reused.clone(),
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([97; 16]),
            item_index: 0,
        },
    );
    h.record_wait_tool_request(&reused);
    h.activate_waits_for(&cid, tau_proto::ObservationId::from_bytes([96; 16]));
    h.queue_passive_background_completion_prompt_with_source(
        &cid,
        &reused,
        Some(tau_proto::ObservationId::from_bytes([94; 16])),
        Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([91; 16]),
            item_index: 0,
        }),
    );
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: reused.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("generation two".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([98; 16])),
    );
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(reused.clone(), cid.clone());
    h.queue_passive_background_completion_prompt(&cid, &reused);

    let second_plural = AgentToolCall {
        call_ref: Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([99; 16]),
            item_index: 0,
        }),
        id: "plural-multi-second-wait".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(vec![
                CborValue::Text(reused.to_string()),
                CborValue::Text(second_other.to_string()),
            ]),
        )]),
    };
    seed_tools_running(&mut h, &cid, vec![second_plural.id.clone()]);
    h.handle_wait_tool_call(&cid, &second_plural, ToolName::new("wait"))
        .expect("second plural wait");
    h.record_wait_tool_call_ref(
        &cid,
        reused.clone(),
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([100; 16]),
            item_index: 0,
        },
    );
    h.record_wait_tool_request(&reused);
    h.activate_waits_for(&cid, tau_proto::ObservationId::from_bytes([101; 16]));
    h.queue_passive_background_completion_prompt_with_source(
        &cid,
        &reused,
        Some(tau_proto::ObservationId::from_bytes([98; 16])),
        Some(tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([97; 16]),
            item_index: 0,
        }),
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .filter(|prompt| prompt.text == notice)
            .count(),
        2,
        "each released generation retains its own completion notice"
    );

    for id in [&first_other, &second_other, &reused] {
        h.record_wait_tool_result(
            &final_tool_result(id.as_str(), "slow", "done"),
            Some(tau_proto::ObservationId::random()),
        );
    }
    for (index, expected_notices) in [1, 0].into_iter().enumerate() {
        let bare = AgentToolCall {
            call_ref: Some(tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes(
                    [u8::try_from(102 + index).expect("small index"); 16],
                ),
                item_index: 0,
            }),
            id: format!("plural-multi-bare-{index}").into(),
            name: ToolName::new("wait"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(Vec::new()),
        };
        seed_tools_running(&mut h, &cid, vec![bare.id.clone()]);
        h.handle_wait_tool_call(&cid, &bare, ToolName::new("wait"))
            .expect("consume released generation");
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .iter()
                .filter(|prompt| prompt.text == notice)
                .count(),
            expected_notices,
            "notice count after released generation {index}"
        );
    }

    h.record_wait_tool_call_ref(
        &cid,
        reused.clone(),
        tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::random(),
            item_index: 0,
        },
    );
    h.record_wait_tool_request(&reused);
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: reused.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("generation four".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::from_bytes([104; 16])),
    );
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(reused.clone(), cid.clone());
    h.queue_passive_background_completion_prompt(&cid, &reused);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .filter(|prompt| prompt.text == notice)
            .count(),
        1,
        "the current generation queues its own notice after completion"
    );
    h.shutdown().expect("shutdown");
}

/// Waiting explicitly for the current reused generation must restore the one
/// generic notice still needed by an older released generation. This applies to
/// both singular exact and plural exact-all consumption.
#[test]
fn current_generation_exact_waits_restore_released_generation_notice() {
    for plural in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = echo_harness(td.path().join("state")).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        let reused = ToolCallId::from("current-wait-reused");
        let other = ToolCallId::from("current-wait-other");
        let old_call_ref = tau_proto::ToolCallRef {
            declaration: tau_proto::ObservationId::from_bytes([111; 16]),
            item_index: 0,
        };
        let old_terminal = tau_proto::ObservationId::from_bytes([113; 16]);
        let agent_id = h.ensure_agent_id_for_agent(&cid).expect("test agent id");
        assert!(h.append_best_effort_observation(
            &cid,
            old_call_ref.declaration,
            Event::ProviderResponseFinished(tau_proto::ProviderResponseFinished {
                dispatch_to_first_semantic_us: None,
                compaction_input_bytes: None,
                error_category: None,
                automatic_compaction_decision: None,
                estimated_api_cost_rates: None,
                estimated_api_cost_increment: None,
                agent_prompt_id: test_agent_prompt_id("current-wait-old"),
                agent_id: crate::parse_agent_id(&agent_id),
                output_items: vec![tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
                    call_id: reused.clone(),
                    name: ToolName::new("slow"),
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
        ));
        assert!(h.append_best_effort_observation(
            &cid,
            tau_proto::ObservationId::from_bytes([121; 16]),
            Event::AgentToolTerminalClassified(tau_proto::AgentToolTerminalClassified {
                call: old_call_ref,
                terminal: old_terminal,
                cause: tau_proto::ToolTerminalCause::Completed,
            }),
        ));
        assert!(h.append_best_effort_observation(
            &cid,
            old_terminal,
            Event::ToolBackgroundResult(tau_proto::ToolBackgroundResult {
                provider_content: Vec::new(),
                captured_output: None,
                call_id: reused.clone(),
                tool_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Text("released generation".to_owned()),
                display: None,
                originator: tau_proto::PromptOriginator::User,
            }),
        ));
        for (index, call_id) in [&reused, &other].into_iter().enumerate() {
            h.tool_routing
                .tool_runtime
                .tool_agents
                .insert(call_id.clone(), cid.clone());
            h.tool_routing.tool_runtime.pending_tools.insert(
                call_id.clone(),
                PendingTool {
                    cancellable: true,
                    name: ToolName::new("slow"),
                    internal_name: ToolName::new("slow"),
                    tool_type: tau_proto::ToolType::Function,
                    provider_media: None,
                    image_storage: Default::default(),
                },
            );
            h.record_wait_tool_call_ref(
                &cid,
                call_id.clone(),
                if call_id == &reused {
                    old_call_ref
                } else {
                    tau_proto::ToolCallRef {
                        declaration: tau_proto::ObservationId::from_bytes(
                            [u8::try_from(111 + index).expect("small index"); 16],
                        ),
                        item_index: 0,
                    }
                },
            );
            h.record_wait_tool_request(call_id);
        }
        h.record_wait_background_result(
            &cid,
            tau_proto::ToolBackgroundResult {
                provider_content: Vec::new(),
                captured_output: None,
                call_id: reused.clone(),
                tool_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Text("released generation".to_owned()),
                display: None,
                originator: tau_proto::PromptOriginator::User,
            },
            Some(old_terminal),
        );
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .insert(reused.clone(), cid.clone());
        h.queue_passive_background_completion_prompt_with_source(
            &cid,
            &reused,
            Some(old_terminal),
            Some(old_call_ref),
        );

        let reserving_wait = AgentToolCall {
            call_ref: Some(tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes([114; 16]),
                item_index: 0,
            }),
            id: "current-wait-reserving".into(),
            name: ToolName::new("wait"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(vec![(
                CborValue::Text("tool_call_ids".to_owned()),
                CborValue::Array(vec![
                    CborValue::Text(reused.to_string()),
                    CborValue::Text(other.to_string()),
                ]),
            )]),
        };
        seed_tools_running(&mut h, &cid, vec![reserving_wait.id.clone()]);
        h.handle_wait_tool_call(&cid, &reserving_wait, ToolName::new("wait"))
            .expect("reserve old generation");
        h.record_wait_tool_call_ref(
            &cid,
            reused.clone(),
            tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes([115; 16]),
                item_index: 0,
            },
        );
        h.record_wait_tool_request(&reused);
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .remove(&reused);
        h.activate_waits_for(&cid, tau_proto::ObservationId::from_bytes([116; 16]));
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .insert(reused.clone(), cid.clone());
        h.queue_passive_background_completion_prompt_with_source(
            &cid,
            &reused,
            Some(old_terminal),
            Some(old_call_ref),
        );

        h.record_wait_background_result(
            &cid,
            tau_proto::ToolBackgroundResult {
                provider_content: Vec::new(),
                captured_output: None,
                call_id: reused.clone(),
                tool_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Text("current generation".to_owned()),
                display: None,
                originator: tau_proto::PromptOriginator::User,
            },
            Some(tau_proto::ObservationId::from_bytes([117; 16])),
        );
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .insert(reused.clone(), cid.clone());
        h.queue_passive_background_completion_prompt(&cid, &reused);
        if !plural {
            let old_activation = tau_proto::ObservationId::from_bytes([122; 16]);
            let current_activation = tau_proto::ObservationId::from_bytes([123; 16]);
            let agent = h
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("test agent");
            agent
                .dispatch
                .pending_prompts
                .retain(|prompt| prompt.background_completion.is_some());
            for prompt in &mut agent.dispatch.pending_prompts {
                let correlation = prompt
                    .background_completion
                    .as_ref()
                    .expect("completion correlation");
                prompt.source = PendingPromptSource::ActivatingBackgroundCompletion;
                prompt.activation_observation =
                    Some(if correlation.source_call == Some(old_call_ref) {
                        old_activation
                    } else {
                        current_activation
                    });
            }
            let current_identity = HashSet::from([(
                tau_proto::ToolCallRef {
                    declaration: tau_proto::ObservationId::from_bytes([115; 16]),
                    item_index: 0,
                },
                tau_proto::ObservationId::from_bytes([117; 16]),
            )]);
            assert!(h.has_pending_wait_preempting_prompt_filtered(
                &cid,
                &current_identity,
                DeliveryDeadlineKind::WaitTool,
                false,
            ));
            assert_eq!(
                h.pending_wait_preempting_activation_filtered(
                    &cid,
                    &current_identity,
                    DeliveryDeadlineKind::WaitTool,
                    false,
                ),
                Some(old_activation),
                "exact-current wait is preempted by the older generation's notice"
            );
            let old_identity = HashSet::from([(old_call_ref, old_terminal)]);
            assert!(h.has_pending_wait_preempting_prompt_filtered(
                &cid,
                &old_identity,
                DeliveryDeadlineKind::WaitAny,
                false,
            ));
            assert_eq!(
                h.pending_wait_preempting_activation_filtered(
                    &cid,
                    &old_identity,
                    DeliveryDeadlineKind::WaitAny,
                    false,
                ),
                Some(current_activation),
                "bare-oldest wait is preempted by the newer generation's notice"
            );
            for prompt in &mut h
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("test agent")
                .dispatch
                .pending_prompts
            {
                prompt.source = PendingPromptSource::PassiveBackgroundCompletion;
                prompt.activation_observation = None;
            }
        }
        if plural {
            h.record_wait_background_result(
                &cid,
                tau_proto::ToolBackgroundResult {
                    provider_content: Vec::new(),
                    captured_output: None,
                    call_id: other.clone(),
                    tool_name: ToolName::new("slow"),
                    tool_type: tau_proto::ToolType::Function,
                    result: CborValue::Text("other".to_owned()),
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                },
                Some(tau_proto::ObservationId::from_bytes([118; 16])),
            );
        }

        let current_wait = AgentToolCall {
            call_ref: Some(tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes([119; 16]),
                item_index: 0,
            }),
            id: if plural {
                "current-wait-plural".into()
            } else {
                "current-wait-exact".into()
            },
            name: ToolName::new("wait"),
            tool_type: tau_proto::ToolType::Function,
            arguments: if plural {
                CborValue::Map(vec![(
                    CborValue::Text("tool_call_ids".to_owned()),
                    CborValue::Array(vec![
                        CborValue::Text(reused.to_string()),
                        CborValue::Text(other.to_string()),
                    ]),
                )])
            } else {
                CborValue::Map(vec![(
                    CborValue::Text("tool_call_id".to_owned()),
                    CborValue::Text(reused.to_string()),
                )])
            },
        };
        let notice = background_completion_prompt(&reused);
        let delivered_notice_count_before = event_log_count(&h, |event| {
            matches!(event, Event::AgentPromptSubmitted(prompt) if prompt.text == notice)
                || matches!(event, Event::AgentPromptSteered(prompt) if prompt.text == notice)
        });
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .iter()
                .any(|prompt| {
                    prompt
                        .background_completion
                        .as_ref()
                        .is_some_and(|correlation| {
                            correlation.source_call == Some(old_call_ref)
                                && correlation.source_terminal == Some(old_terminal)
                        })
                }),
            "released-generation notice is pending before current wait"
        );
        seed_tools_running(&mut h, &cid, vec![current_wait.id.clone()]);
        h.handle_wait_tool_call(&cid, &current_wait, ToolName::new("wait"))
            .expect("consume current generation");
        if plural {
            h.commit_exact_all_wait_terminal(&cid, &current_wait.id);
        }
        let pending_notice_count = h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .filter(|prompt| {
                prompt.text == notice
                    && prompt
                        .background_completion
                        .as_ref()
                        .is_some_and(|correlation| {
                            correlation.source_call == Some(old_call_ref)
                                && correlation.source_terminal == Some(old_terminal)
                        })
            })
            .count();
        let delivered_notice_count_after = event_log_count(&h, |event| {
            matches!(event, Event::AgentPromptSubmitted(prompt) if prompt.text == notice)
                || matches!(event, Event::AgentPromptSteered(prompt) if prompt.text == notice)
        });
        assert!(
            pending_notice_count == 1
                || delivered_notice_count_after > delivered_notice_count_before,
            "{plural:?} current-generation wait must preserve the released-generation notice"
        );
        assert!(
            !h.tool_routing
                .tool_runtime
                .suppressed_background_completion_prompts
                .contains(&(cid.clone(), reused.clone())),
            "{plural:?} current-generation wait must release display-ID suppression"
        );

        h.record_wait_tool_result(
            &final_tool_result(other.as_str(), "slow", "done"),
            Some(tau_proto::ObservationId::random()),
        );
        let bare = AgentToolCall {
            call_ref: Some(tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::from_bytes([120; 16]),
                item_index: 0,
            }),
            id: "current-wait-bare".into(),
            name: ToolName::new("wait"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(Vec::new()),
        };
        seed_tools_running(&mut h, &cid, vec![bare.id.clone()]);
        h.handle_wait_tool_call(&cid, &bare, ToolName::new("wait"))
            .expect("consume released generation");
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .iter()
                .all(|prompt| {
                    prompt
                        .background_completion
                        .as_ref()
                        .is_none_or(|correlation| {
                            correlation.source_call != Some(old_call_ref)
                                || correlation.source_terminal != Some(old_terminal)
                        })
                }),
            "bare delivery removes only the released generation's notice"
        );
        h.shutdown().expect("shutdown");
    }
}

/// Background tool completion stays with a preserved tool-backed delegate.
///
/// A sub-agent can finish after its foreground receives the synthetic
/// background placeholder while the real tool is still running. Tool-backed
/// delegate agents are now detached instead of removed at completion, so
/// the late completion prompt must remain owned by the delegate conversation;
/// otherwise a resumed delegate could not receive results from tools it
/// started.
#[test]
fn background_completion_from_preserved_delegate_queues_on_delegate() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let delegate_events = connect_test_tool(&mut h, "conn-delegate");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-delegate"),
        ToolSpec {
            exec_signature: None,
            cancellable: true,
            provider_scope: None,
            name: ToolName::new("agent_start"),
            model_visible_name: None,
            description: None,
            parameters: None,
            tool_type: tau_proto::ToolType::Function,
            format: None,
            tags: Vec::new(),
            enabled_by_default: true,
            background_support: None,
            examples: Vec::new(),
        },
    );
    let _ = connect_ready_configured_extension(
        &mut h,
        "conn-slow",
        "configured-conn-slow",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-slow"),
        ToolSpec {
            exec_signature: None,
            cancellable: true,
            provider_scope: None,
            name: ToolName::new("slow"),
            model_visible_name: None,
            description: None,
            parameters: None,
            tool_type: tau_proto::ToolType::Function,
            format: None,
            tags: Vec::new(),
            enabled_by_default: true,
            background_support: Some(tau_proto::BackgroundSupport::Instant),
            examples: Vec::new(),
        },
    );
    let parent_cid = ensure_test_user_agent(&mut h);
    let main_spid: AgentPromptId = test_agent_prompt_id("sp-main");
    seed_agent_thinking(&mut h, &parent_cid, "sp-main");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(main_spid.clone(), parent_cid.clone());
    h.publish_for_agent(
        &parent_cid,
        Event::UiPromptSubmitted(UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "delegate slow work".to_owned(),
            agent_id: tau_proto::AgentId::parse("agent").expect("agent id"),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        }),
    );
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: main_spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "delegate-call".into(),
            name: ToolName::new("agent_start"),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("main delegate call");

    let mut query = ext_query("q-bg");
    query.tool_call_id = Some("delegate-call".into());
    h.handle_start_agent_request(&crate::test_connection_id("conn-delegate"), query)
        .expect("side query");
    let side_cid = ext_query_cid(&h, "q-bg").expect("side conversation");
    let side_agent_id = durable_agent_id_for_conversation(&h, &side_cid);
    let side_originator = h.agent_runtime.agent_registry.agents[&side_cid]
        .identity
        .originator
        .clone();
    let side_spid = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(spid, prompt_cid)| (prompt_cid == &side_cid).then_some(spid.clone()))
        .expect("side prompt id");
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: side_spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "slow-call".into(),
            name: ToolName::new("slow"),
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
        usage: None,
        originator: side_originator.clone(),
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("side tool call");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ProviderToolResult(result)
            if result.call_id.as_str() == "slow-call"
                && result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id.as_str() == "slow-call"
                && result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResultDisplay(result)
            if result.call_id.as_str() == "slow-call"
                && result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
    )));
    let placeholder_positions = [
        event_log_position(&h, |event| {
            matches!(
                event,
                Event::ProviderToolResult(result)
                    if result.call_id.as_str() == "slow-call"
                        && result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
            )
        }),
        event_log_position(&h, |event| {
            matches!(
                event,
                Event::ToolResult(result)
                    if result.call_id.as_str() == "slow-call"
                        && result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
            )
        }),
        event_log_position(&h, |event| {
            matches!(
                event,
                Event::ToolResultDisplay(result)
                    if result.call_id.as_str() == "slow-call"
                        && result.kind == tau_proto::ToolResultKind::BackgroundPlaceholder
            )
        }),
    ]
    .map(|position| position.expect("placeholder event"));
    assert!(placeholder_positions[0] < placeholder_positions[1]);
    assert!(placeholder_positions[1] < placeholder_positions[2]);

    let followup_spid = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(spid, prompt_cid)| (prompt_cid == &side_cid).then_some(spid.clone()))
        .expect("side follow-up prompt id");
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: followup_spid.clone(),
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![ContextItem::Message(MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::Assistant,
            content: vec![ContentPart::Text {
                text: "side answer".to_owned(),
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
        originator: side_originator,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("finish side conversation");
    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .contains_key(&side_cid),
        "tool-backed delegate conversation is detached/preserved after completion"
    );
    assert_eq!(
        h.tool_routing.tool_runtime.tool_agents.get("slow-call"),
        Some(&side_cid)
    );
    assert_settled_delegate_owner(&h, &side_cid, None);
    let results = delegate_events
        .lock()
        .expect("delegate events")
        .iter()
        .filter_map(|routed| match peel_inner_event(&routed.frame) {
            Some(Event::StartAgentResult(result)) if result.query_id == "q-bg" => {
                Some((result.text.clone(), result.error.clone()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results, vec![("side answer".to_owned(), None)]);
    assert!(matches!(
        h.submit_prompt_to_agent(
            test_session_id("s1"),
            side_agent_id.as_str(),
            "follow-up while slow-call runs".to_owned()
        )
        .expect("follow-up input"),
        PromptSubmission::Dispatched
    ));
    assert_ne!(
        active_prompt_for(&h, &side_cid),
        followup_spid,
        "the follow-up must own a new provider dispatch"
    );
    assert_eq!(
        h.tool_routing.tool_runtime.tool_agents.get("slow-call"),
        Some(&side_cid),
        "the old background tool remains routed during the new inference"
    );

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-slow"),
        Event::ToolResultReported(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "slow-call".into(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("real output".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::Final,
            originator: tau_proto::PromptOriginator::User,

            display: None,
        }),
    )
    .expect("late tool result");

    assert!(event_log_contains(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::ToolBackgroundResult(result)
                if result.call_id.as_str() == "slow-call"
                    && matches!(&result.result, CborValue::Text(text) if text == "real output")
        )
    ));
    let canonical_position = event_log_position(&h, |event| {
        matches!(
            event,
            Event::ToolBackgroundResult(result) if result.call_id.as_str() == "slow-call"
        )
    })
    .expect("canonical background result");
    let display_position = event_log_position(&h, |event| {
        matches!(
            event,
            Event::ToolBackgroundResultDisplay(result)
                if result.call_id.as_str() == "slow-call"
        )
    })
    .expect("background display projection");
    assert!(canonical_position < display_position);
    let parent = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&parent_cid)
        .expect("parent conversation remains live");
    assert!(
        parent
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&"slow-call".into()))
    );
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .get("slow-call"),
        Some(&side_cid),
        "late background completions stay routed to the preserved delegate"
    );

    h.shutdown().expect("shutdown");
}

/// A completed internal delegate must accept follow-up input while its old
/// background tool still runs; that tool is not replacement foreground work.
/// User and peer activations must dispatch without losing the late tool result
/// or completing the original delegate request a second time.
#[test]
fn completed_internal_delegate_with_background_tool_accepts_followup_input() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let _ = connect_ready_configured_extension(
        &mut h,
        "conn-slow",
        "configured-conn-slow",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-slow"),
        instant_background_test_tool_spec("slow"),
    );
    let parent = ensure_test_user_agent(&mut h);
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert("delegate-call".into(), parent.clone());
    let mut query = ext_query("q-background-delegate");
    query.tool_call_id = Some("delegate-call".into());
    h.handle_start_agent_request(&crate::test_connection_id(HARNESS_CONNECTION_ID), query)
        .expect("start internal delegate");
    let cid = ext_query_cid(&h, "q-background-delegate").expect("delegate");
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let initial = read_nth_prompt_created(&h, 0);
    let originator = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .originator
        .clone();
    let mut response =
        provider_tool_response(&initial, "preview", "slow", CborValue::Map(Vec::new()));
    response.originator = originator.clone();
    h.handle_provider_response_finished(response)
        .expect("start preview");
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"preview".into())
    );
    let continuation = active_prompt_for(&h, &cid);
    let mut terminal = provider_text_response(&continuation, agent_id.clone(), "preview running");
    terminal.originator = originator;
    h.handle_provider_response_finished(terminal)
        .expect("finish delegate");
    assert_settled_delegate_owner(&h, &cid, None);
    assert!(matches!(
        h.submit_prompt_to_agent(
            test_session_id("s1"),
            agent_id.as_str(),
            "stop preview".to_owned()
        )
        .expect("follow-up input"),
        PromptSubmission::Dispatched
    ));
    assert_eq!(
        h.tool_routing.tool_runtime.tool_agents.get("preview"),
        Some(&cid),
        "follow-up dispatch does not cancel or transfer the background tool"
    );
    h.handle_provider_response_finished(provider_text_response(
        &active_prompt_for(&h, &cid),
        agent_id.clone(),
        "user input received",
    ))
    .expect("finish user turn");
    h.handle_message_tool_call(
        &parent,
        &message_tool_call("peer-followup", agent_id.as_str(), "cancel preview"),
        ToolName::new(path_crate_harness::subagents_tool::MESSAGE_TOOL_NAME),
    )
    .expect("peer follow-up");
    h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(180));
    let message_prompt = active_prompt_for(&h, &cid);
    assert!(
        durable_agent_message_received_events(&h)
            .iter()
            .any(|message| {
                message.recipient_id == agent_id && message.message.body() == "cancel preview"
            })
    );
    h.handle_provider_response_finished(provider_text_response(
        &message_prompt,
        agent_id.clone(),
        "peer input received",
    ))
    .expect("finish peer turn");
    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-slow"),
        Event::ToolResultReported(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "preview".into(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("preview stopped".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::Final,
            originator: tau_proto::PromptOriginator::User,
            display: None,
        }),
    )
    .expect("late preview result");
    h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(180));
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .get("preview"),
        Some(&cid)
    );
    h.handle_provider_response_finished(provider_text_response(
        &active_prompt_for(&h, &cid),
        agent_id.clone(),
        "preview result received",
    ))
    .expect("finish background completion turn");
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::StartAgentResult(result) if result.query_id == "q-background-delegate"
        )),
        1,
        "follow-up turns must not complete the original delegate request again"
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    h.shutdown().expect("shutdown");
    let mut restored =
        echo_harness_for("classification-only", td.path()).expect("cold journal reader");
    assert!(
        restored
            .restored_agent_runtime_from_log(agent_id.as_str())
            .originator
            .is_user(),
        "cold replay agrees that the completed delegate is an ordinary agent"
    );
    restored.shutdown().expect("shutdown reader");
}

/// An active tool round folds the real background completion notice into a
/// typed steering fact rather than relying on text classification in the UI.
#[test]
fn active_background_completion_steering_carries_typed_provenance() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let call_id = ToolCallId::from("typed-active-completion");
    h.set_agent_turn_state(
        &cid,
        AgentTurnState::ToolsRunning {
            remaining_calls: vec![call_id.clone()].into(),
        },
    );

    h.queue_background_completion_prompt_without_advancing(&cid, &call_id);
    h.maybe_complete_agent_turn_for(&cid, call_id.as_str());

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSteered(steered)
            if steered.text == background_completion_prompt(&call_id)
                && steered.message_class == tau_proto::PromptMessageClass::Internal
                && steered.internal_kind
                    == Some(tau_proto::InternalPromptKind::BackgroundToolCompletion)
    )));
    h.shutdown().expect("shutdown");
}

/// Regression: background errors clear the same actual-running state as
/// background results, without affecting unrelated tool calls that already
/// dispatched.
#[test]
fn background_error_clears_actual_running_call() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let tool_events = connect_ready_configured_extension(
        &mut h,
        "conn-bg-error-drain",
        "configured-conn-bg-error-drain",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-error-drain"),
        scheduled_test_tool_spec("bg_exclusive", tau_proto::BackgroundSupport::Instant),
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-error-drain"),
        scheduled_test_tool_spec(
            "queued_update_after_error",
            tau_proto::BackgroundSupport::Never,
        ),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-bg-error-drain");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid);
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: "bg-exclusive-running".into(),
                name: ToolName::new("bg_exclusive"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "queued-update-after-error".into(),
                name: ToolName::new("queued_update_after_error"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
        ],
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("tool response");

    assert_eq!(
        tool_invoke_call_ids(&tool_events),
        vec![
            "bg-exclusive-running".to_owned(),
            "queued-update-after-error".to_owned(),
        ]
    );
    assert_eq!(background_placeholder_count(&h, "bg-exclusive-running"), 1);
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"bg-exclusive-running".into())
    );
    assert_eq!(h.tool_routing.tool_runtime.tool_turn.pending_len(), 0);

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-bg-error-drain"),
        Event::ToolErrorReported(tool_error(
            "bg-exclusive-running",
            "bg_exclusive",
            "background failure",
        )),
    )
    .expect("background error accepted");

    assert_eq!(
        tool_invoke_call_ids(&tool_events),
        vec![
            "bg-exclusive-running".to_owned(),
            "queued-update-after-error".to_owned(),
        ]
    );
    assert_eq!(background_error_count(&h, "bg-exclusive-running"), 1);
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"bg-exclusive-running".into())
    );
    assert_eq!(h.tool_routing.tool_runtime.tool_turn.pending_len(), 0);
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("bg-exclusive-running")
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("queued-update-after-error")
    );

    h.shutdown().expect("shutdown");
}

/// Regression: a cancelled backgrounded call clears actual-running state
/// and publishes a background error instead of an invalid terminal
/// cancellation.
#[test]
fn background_cancel_clears_actual_running_call() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let tool_events = connect_ready_configured_extension(
        &mut h,
        "conn-bg-cancel-drain",
        "configured-conn-bg-cancel-drain",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-cancel-drain"),
        scheduled_test_tool_spec("bg_exclusive_cancel", tau_proto::BackgroundSupport::Instant),
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-cancel-drain"),
        scheduled_test_tool_spec(
            "queued_update_after_cancel",
            tau_proto::BackgroundSupport::Never,
        ),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-bg-cancel-drain");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: tau_proto::AgentId::parse("main").expect("agent id"),
        output_items: vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: "bg-exclusive-cancel-running".into(),
                name: ToolName::new("bg_exclusive_cancel"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "queued-update-after-cancel".into(),
                name: ToolName::new("queued_update_after_cancel"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
        ],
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("tool response");

    assert_eq!(
        tool_invoke_call_ids(&tool_events),
        vec![
            "bg-exclusive-cancel-running".to_owned(),
            "queued-update-after-cancel".to_owned(),
        ]
    );
    assert_eq!(
        background_placeholder_count(&h, "bg-exclusive-cancel-running"),
        1
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"bg-exclusive-cancel-running".into())
    );
    assert_eq!(h.tool_routing.tool_runtime.tool_turn.pending_len(), 0);
    h.tool_routing
        .tool_runtime
        .pending_cancellation_observations
        .insert(
            "bg-exclusive-cancel-running".into(),
            tau_proto::ObservationId::from_bytes([79; 16]),
        );

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-bg-cancel-drain"),
        Event::ToolCancelledReported(tau_proto::ToolCancelled {
            output: None,
            captured_output: None,
            presentation: Default::default(),
            call_id: "bg-exclusive-cancel-running".into(),
            tool_name: ToolName::new("bg_exclusive_cancel"),
            tool_type: tau_proto::ToolType::Function,
            display: None,
        }),
    )
    .expect("background cancellation accepted");

    assert_eq!(
        tool_invoke_call_ids(&tool_events),
        vec![
            "bg-exclusive-cancel-running".to_owned(),
            "queued-update-after-cancel".to_owned(),
        ]
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&"bg-exclusive-cancel-running".into())
    );
    assert_eq!(h.tool_routing.tool_runtime.tool_turn.pending_len(), 0);
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("bg-exclusive-cancel-running")
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key("queued-update-after-cancel")
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelled(cancelled)
            if cancelled.call_id.as_str() == "bg-exclusive-cancel-running"
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id.as_str() == "bg-exclusive-cancel-running"
                && error.message == "Tool cancelled"
    )));
    assert!(
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .contains_key("bg-exclusive-cancel-running")
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundResult(result)
            if result.call_id.as_str() == "bg-exclusive-cancel-running"
    )));
    let mut pending = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts
        .iter()
        .filter(|prompt| {
            prompt
                .background_completion
                .as_ref()
                .is_some_and(|completion| {
                    completion.call_id.as_str() == "bg-exclusive-cancel-running"
                })
        })
        .cloned()
        .collect::<Vec<_>>();
    h.materialize_background_completion_notices(&mut pending);
    assert!(
        pending.iter().any(|prompt| {
            prompt.text.contains("bg-exclusive-cancel-running")
                && prompt.text.contains("status: terminal")
                && !prompt.trusted_internal_spans.is_empty()
        }),
        "pending: {pending:?}"
    );

    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let terminal = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent records")
        .into_iter()
        .find_map(|record| {
            matches!(
                &record.event,
                Event::ToolBackgroundError(error)
                    if error.call_id.as_str() == "bg-exclusive-cancel-running"
            )
            .then_some(record.observation_id)
        })
        .expect("background cancellation terminal");
    let session_id = h.session_runtime.current_session_id.clone();
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(&sp, session_id.as_str());
    let restored_id = agent_id.clone();
    let mut reopened = echo_harness_with_start_reason_before_session_init(
        session_id.as_str(),
        &sp,
        tau_proto::SessionStartReason::Resume,
        Box::new(move |h| {
            let cid = h
                .runtime_agent_id_for_target_agent(Some(restored_id.as_str()))
                .expect("restored route");
            assert!(
                !h.session_runtime
                    .agent_store
                    .agent_history_is_evicted(&restored_id)
            );
            let restored = h
                .restored_background_tool_states_for_agent(&cid)
                .into_iter()
                .find(|state| state.placeholder.call_id.as_str() == "bg-exclusive-cancel-running")
                .expect("restored cancelled background generation");
            assert_eq!(restored.terminal_observation, Some(terminal));
            assert!(matches!(
                restored.terminal_cause,
                Some(tau_proto::ToolTerminalCause::Cancellation { .. })
            ));
        }),
    )
    .expect("cold reopen");
    let reopened_cid = reopened
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("reopened agent");
    let wait_call = AgentToolCall {
        call_ref: None,
        id: "wait-restored-cancel".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_id".to_owned()),
            CborValue::Text("bg-exclusive-cancel-running".to_owned()),
        )]),
    };
    seed_tools_running(&mut reopened, &reopened_cid, vec![wait_call.id.clone()]);
    reopened
        .handle_wait_tool_call(&reopened_cid, &wait_call, ToolName::new("wait"))
        .expect("consume restored cancellation");
    assert!(event_log_contains_any_source(&reopened, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id == wait_call.id
                && cbor_map_text(&result.result, "outcome") == Some("canceled")
    )));
    reopened.shutdown().expect("shutdown reopened harness");
}

/// A committed background placeholder closes the foreground round even though
/// the real call remains live; stale runtime-only call entries must not strand
/// that continuation or duplicate the canonical placeholder.
#[test]
fn background_placeholder_repairs_stale_foreground_projection() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    h.config.selected_model = Some("test/model".into());
    let _tool = connect_test_tool(&mut h, "background-repair-tool");
    h.tool_routing.registry.register(
        &crate::test_connection_id("background-repair-tool"),
        scheduled_test_tool_spec("background_repair", tau_proto::BackgroundSupport::Never),
    );
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(
        &cid,
        PendingPrompt::user("start background repair".to_owned()),
    )
    .expect("dispatch prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &prompt,
        "background-repair-call",
        "background_repair",
        CborValue::Map(Vec::new()),
    ))
    .expect("dispatch tool");
    let call_id: ToolCallId = "background-repair-call".into();
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .begin_backgrounding(&call_id)
    );
    h.observe_tool_backgrounded(&call_id);
    let AgentTurnState::ToolsRunning { remaining_calls } = &mut h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .turn_state
    else {
        panic!("tool round must be running");
    };
    remaining_calls.push("stale-background-projection".into());

    h.publish_synthetic_background_result(&call_id);

    assert_eq!(background_placeholder_count(&h, call_id.as_str()), 1);
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        2,
        "placeholder must start exactly one continuation"
    );
    let successor = read_nth_prompt_created(&h, 1);
    assert_eq!(
        agent_event_count(&h, |event| matches!(
            event,
            Event::AgentInferenceDispatchStarted(started)
                if started.agent_prompt_id == successor.agent_prompt_id
        )),
        1,
        "placeholder repair must commit one durable successor"
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

/// Regression for tau-agent-95m: the harness host API used by the built-in
/// `cancel` tool must only accept target calls owned by the requesting
/// conversation. Otherwise one agent that learns another agent's call id can
/// broadcast a cancellation request for unrelated work.
#[test]
fn cancel_request_api_rejects_non_owner_conversation() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let owner = AgentId::parse("owner").expect("owner id");
    let attacker = AgentId::parse("attacker").expect("attacker id");
    let target: ToolCallId = "owned-running-call".into();

    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(target.clone(), owner.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        target.clone(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("slow_tool"),
            internal_name: ToolName::new("slow_tool"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );

    assert!(!h.is_running_cancellable_tool_call_for(&attacker, &target));
    assert_eq!(
        h.publish_tool_cancel_request_for(&attacker, None, target.clone())
            .expect_err("non-owner must not cancel the call"),
        "unknown-tool-call"
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelRequest(request) if request.target_call_id == target
    )));

    assert!(h.is_running_cancellable_tool_call_for(&owner, &target));
    h.publish_tool_cancel_request_for(&owner, None, target.clone())
        .expect("owner may cancel the call");
    h.process_tool_cancellation_deadlines(Instant::now());
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelRequest(request) if request.target_call_id == target
    )));

    h.shutdown().expect("shutdown");
}

/// Regression: harness-authored turn cancellation must not publish a second
/// transcript-terminal `ToolCancelled` after a background placeholder has
/// already closed the foreground tool round. Backgrounded calls are completed
/// through the durable background channel instead.
#[test]
fn cancel_remaining_backgrounded_extension_call_publishes_background_error_only() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _tool_events = connect_test_tool(&mut h, "conn-cancel-bg");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-cancel-bg"),
        instant_background_test_tool_spec("cancel_bg_tool"),
    );

    let cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-cancel-bg-tool");
    seed_agent_thinking(&mut h, &cid, spid.as_str());
    let target_agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), cid.clone());
    h.prompt_coordination
        .prompt_runtime
        .estimated_cost_rates
        .insert(spid.clone(), tau_proto::ESTIMATED_API_COST_FALLBACK);
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        agent_prompt_id: spid,
        agent_id: crate::parse_agent_id(&target_agent_id),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "cancel-bg-call".into(),
            name: ToolName::new("cancel_bg_tool"),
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
        provider_attempt: Default::default(),
        usage: Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 1_000_000,
            ..tau_proto::ProviderTokenUsage::default()
        }),
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("tool call routed");

    let call_id: ToolCallId = "cancel-bg-call".into();
    assert_eq!(background_placeholder_count(&h, call_id.as_str()), 1);
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&call_id)
    );

    h.cancel_remaining_tool_calls(
        &cid,
        vec![call_id.clone()],
        BackgroundCompletionPromptMode::QueuePassive,
    );

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelRequest(request) if request.target_call_id == call_id
    )));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelled(cancelled) if cancelled.call_id == call_id
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id == call_id && error.message == "Tool call canceled"
    )));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::HarnessNotice(notice) if notice.kind == tau_proto::notice_kind::HARNESS_FAILURE
    )));
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .contains_key(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call_id)
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| {
                prompt.text == background_completion_prompt(&call_id) && prompt.is_internal()
            }),
        "live-branch cancellation should leave a queued internal completion notice"
    );

    h.shutdown().expect("shutdown");
}

/// Regression: a passive background notice left on the canceled live branch
/// must not block ordinary queued work for other agents. Once passive-only
/// queues are ignored by `next_runnable_agent`, live cancellation should still
/// advance the global queue so another agent's normal prompt can run.
#[test]
fn live_cancel_passive_notice_still_advances_other_runnable_agent() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let cancel_cid = ensure_test_user_agent(&mut h);
    publish_test_tool_declaration(&mut h, &cancel_cid, "live-cancel-bg-with-other-agent");
    let cancel_agent_id = h.agent_runtime.agent_registry.agents[&cancel_cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    let other_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&other_cid)
        .expect("other conversation")
        .dispatch
        .pending_prompts
        .push_back(PendingPrompt::user("other agent prompt".to_owned()));

    let call_id: ToolCallId = "live-cancel-bg-with-other-agent".into();
    h.tool_routing.tool_runtime.pending_tools.insert(
        call_id.clone(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("live_cancel_bg_tool"),
            internal_name: ToolName::new("live_cancel_bg_tool"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call_id.clone(), cancel_cid.clone());
    h.tool_routing
        .tool_runtime
        .tool_turn
        .record_unqueued_in_flight(
            cancel_cid.clone(),
            call_id.clone(),
            ToolTurnCategories::default(),
        );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .begin_backgrounding(&call_id)
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .mark_backgrounded(&call_id)
    );
    h.publish_synthetic_background_result(&call_id);
    seed_tools_running(&mut h, &cancel_cid, vec![call_id.clone()]);

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&cancel_agent_id)),
            agent_prompt_id: None,
        },
    );

    assert!(
        h.agent_runtime.agent_registry.agents[&cancel_cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| {
                prompt.text == background_completion_prompt(&call_id)
                    && prompt.is_passive_background_completion()
            }),
        "canceled agent should keep only a passive completion notice"
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSubmitted(submitted)
            if submitted.text == background_completion_prompt(&call_id)
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::AgentPromptSubmitted(submitted) if submitted.text == "other agent prompt"
    )));
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&other_cid]
            .turn
            .turn_state,
        AgentTurnState::AgentThinking { .. }
    ));

    h.shutdown().expect("shutdown");
}

/// Regression: a harness-owned, backgrounded `agent_start` must be completed
/// through the background-error channel when delegate teardown cancels it. A
/// second transcript-terminal `ToolCancelled` would make the store reject the
/// already-closed background placeholder branch.
#[test]
fn cancel_backgrounded_builtin_agent_start_publishes_background_error_only() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());
    h.install_internal_tool_handlers(vec![std::sync::Arc::new(TestAgentStartBuiltin)]);

    let parent_cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-builtin-agent-start-bg");
    seed_agent_thinking(&mut h, &parent_cid, spid.as_str());
    let parent_agent_id = h.agent_runtime.agent_registry.agents[&parent_cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), parent_cid.clone());
    let call_id: ToolCallId = "builtin-agent-start-bg".into();
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: crate::parse_agent_id(&parent_agent_id),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: call_id.clone(),
            name: ToolName::new("agent_start"),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("builtin agent_start dispatched");
    assert_eq!(background_placeholder_count(&h, call_id.as_str()), 1);
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&call_id)
    );

    let query_id = format!("test-agent-start-{call_id}");
    let side_cid = ext_query_cid(&h, &query_id).expect("side conversation");
    assert_eq!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&side_cid)
            .and_then(|agent| agent.identity.parent_tool_call_id.as_ref()),
        Some(&call_id)
    );

    h.cancel_remaining_tool_calls(
        &parent_cid,
        vec![call_id.clone()],
        BackgroundCompletionPromptMode::DoNotQueue,
    );

    assert_eq!(background_error_count(&h, call_id.as_str()), 1);
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::ToolCancelled(cancelled) if cancelled.call_id == call_id
        )),
        0
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::HarnessNotice(notice) if notice.kind == tau_proto::notice_kind::HARNESS_FAILURE
    )));
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call_id)
    );

    h.shutdown().expect("shutdown");
}

/// Regression: live turn cancellation of backgrounded builtin `agent_start`
/// must still leave a passive completion notice even though the builtin cancel
/// handler suppresses normal background prompts while synchronously resolving
/// the `StartAgentResult`.
#[test]
fn live_cancel_backgrounded_builtin_agent_start_keeps_passive_completion_notice() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());
    h.install_internal_tool_handlers(vec![std::sync::Arc::new(TestAgentStartBuiltin)]);

    let parent_cid = ensure_test_user_agent(&mut h);
    let spid: AgentPromptId = test_agent_prompt_id("sp-live-builtin-agent-start-bg");
    seed_agent_thinking(&mut h, &parent_cid, spid.as_str());
    let parent_agent_id = h.agent_runtime.agent_registry.agents[&parent_cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(spid.clone(), parent_cid.clone());
    let call_id: ToolCallId = "live-builtin-agent-start-bg".into();
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: spid,
        agent_id: crate::parse_agent_id(&parent_agent_id),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: call_id.clone(),
            name: ToolName::new("agent_start"),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("builtin agent_start dispatched");
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&call_id)
    );

    seed_tools_running(&mut h, &parent_cid, vec![call_id.clone()]);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&parent_agent_id)),
            agent_prompt_id: None,
        },
    );

    assert_eq!(background_error_count(&h, call_id.as_str()), 1);
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelled(cancelled) if cancelled.call_id == call_id
    )));
    assert!(
        h.agent_runtime.agent_registry.agents[&parent_cid]
            .dispatch
            .pending_prompts
            .iter()
            .any(|prompt| {
                prompt.text == background_completion_prompt(&call_id)
                    && prompt.is_passive_background_completion()
            }),
        "live builtin cancellation should not lose the passive completion notice"
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .suppressed_background_completion_prompts
            .contains(&(parent_cid.clone(), call_id.clone()))
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call_id)
    );

    h.shutdown().expect("shutdown");
}

/// Regression: cancellation routing must re-check background state after the
/// cancel request has been published. A future synchronous cancel-request
/// handler may turn a still-foreground call into a backgrounded call without
/// completing it; that must be finalized through `ToolBackgroundError`, not a
/// second foreground `ToolCancelled`.
#[test]
fn cancel_target_rechecks_background_state_after_cancel_request() {
    let (_td, mut h) = setup_routed_test_tool_call("post-request-bg-call", "post_request_bg_tool");
    let call_id: ToolCallId = "post-request-bg-call".into();
    let target = CancelTarget {
        call_id: call_id.clone(),
        tool_name: ToolName::new("post_request_bg_tool"),
        tool_type: tau_proto::ToolType::Function,
        backgrounded: false,
    };

    assert!(!h.cancel_target_should_finish_as_background_error(&target));
    h.publish_event(
        Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
        Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
            target_call_id: call_id.clone(),
        }),
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .begin_backgrounding(&call_id)
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .mark_backgrounded(&call_id)
    );
    h.publish_synthetic_background_result(&call_id);

    assert!(h.cancel_target_should_finish_as_background_error(&target));
    h.finish_backgrounded_tool_cancelled_by_harness(
        target,
        BackgroundCompletionPromptMode::QueuePassive,
    );

    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelled(cancelled) if cancelled.call_id == call_id
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id == call_id && error.message == "Tool call canceled"
    )));
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call_id)
    );

    h.shutdown().expect("shutdown");
}

/// Cancelling a turn while `wait` is blocked must remove the waiter entry. A
/// later wait for the same target should report the cancelled/consumed target,
/// not a stale "existing wait" from the aborted wait call.
#[test]
fn cancel_clears_active_wait_state() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let target_call_id: ToolCallId = "wait-target".into();
    let wait_call_id: ToolCallId = "wait-call".into();

    let target_agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    seed_assistant_tool_round(
        &mut h,
        &cid,
        &[
            (target_call_id.as_str(), "slow"),
            (wait_call_id.as_str(), "wait"),
        ],
    );
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(target_call_id.clone(), cid.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        target_call_id.clone(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("slow"),
            internal_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.record_wait_tool_request(&target_call_id);

    let wait_call = AgentToolCall {
        call_ref: None,
        id: wait_call_id.clone(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_id".to_owned()),
            CborValue::Text(target_call_id.to_string()),
        )]),
    };
    h.handle_wait_tool_call(&cid, &wait_call, ToolName::new("wait"))
        .expect("start wait");
    seed_tools_running(
        &mut h,
        &cid,
        vec![target_call_id.clone(), wait_call_id.clone()],
    );
    let _interceptor = connect_test_tool(&mut h, "user-cancel-terminal-interceptor");
    h.handle_extension_event(
        "user-cancel-terminal-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_CANCELLED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register cancellation interceptor");

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&target_agent_id)),
            agent_prompt_id: None,
        },
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_some()
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&target_call_id)
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&wait_call_id)
    );
    h.handle_extension_event(
        "user-cancel-terminal-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit first cancellation");
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_some()
    );
    h.handle_extension_event(
        "user-cancel-terminal-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit final cancellation");
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_none()
    );

    let second_wait_call = AgentToolCall {
        call_ref: None,
        id: "wait-call-2".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_id".to_owned()),
            CborValue::Text(target_call_id.to_string()),
        )]),
    };
    h.handle_wait_tool_call(&cid, &second_wait_call, ToolName::new("wait"))
        .expect("second wait");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolError(error)
            if error.call_id.as_str() == "wait-call-2"
                && error.message == "already-consumed"
    )));

    h.shutdown().expect("shutdown");
}

/// Cancellation releases only the checkpoint owned by the canceled prompt id;
/// an unrelated ordinary-inference checkpoint must remain fail-closed.
#[test]
fn cancel_while_thinking_keeps_mismatched_inference_dispatch_ownership() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");

    let cid = ensure_test_user_agent(&mut h);
    let canceled_id: AgentPromptId = test_agent_prompt_id("sp-cancel-mismatched-thinking");
    let owned_id: AgentPromptId = test_agent_prompt_id("sp-owned-by-other-dispatch");
    seed_agent_thinking(&mut h, &cid, canceled_id.as_str());
    let target_agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    let agent = h
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("conversation");
    agent.dispatch.in_flight_prompt = Some(canceled_id.clone());
    agent.dispatch.activation_dispatch =
        path_crate_agent::ActivationDispatchState::DispatchUncertain {
            owner: path_crate_agent::InferenceCheckpointOwner::Inference,
            agent_prompt_id: owned_id.clone(),
            through: tau_proto::AgentHead::Root,
            model: Some("test/model".into()),
            operation: Some(tau_proto::PromptOperation::Inference),
            activation_cut: Some(tau_proto::AgentHead::Root),
        };
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(canceled_id.clone(), cid.clone());

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&target_agent_id)),
            agent_prompt_id: Some(canceled_id),
        },
    );

    assert!(matches!(
        &h.agent_runtime.agent_registry.agents[&cid].dispatch.activation_dispatch,
        crate::agent::ActivationDispatchState::DispatchUncertain {
            owner: crate::agent::InferenceCheckpointOwner::Inference,
            agent_prompt_id,
            ..
        } if *agent_prompt_id == owned_id
    ));

    h.shutdown().expect("shutdown");
}

/// Canceled side agents must not transfer their inner background tools
/// to the parent. Otherwise a canceled delegate can leak an inner shell
/// completion prompt and make that inner call waitable in the parent
/// conversation.
#[test]
fn canceled_side_conversation_drops_inner_background_completion() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _ = connect_test_tool(&mut h, "conn-delegate");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-delegate"),
        ToolSpec {
            exec_signature: None,
            cancellable: true,
            provider_scope: None,
            name: ToolName::new("agent_start"),
            model_visible_name: None,
            description: None,
            parameters: None,
            tool_type: tau_proto::ToolType::Function,
            format: None,
            tags: Vec::new(),
            enabled_by_default: true,
            background_support: None,
            examples: Vec::new(),
        },
    );
    let _ = connect_ready_configured_extension(
        &mut h,
        "conn-slow",
        "configured-conn-slow",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-slow"),
        ToolSpec {
            exec_signature: None,
            cancellable: true,
            provider_scope: None,
            name: ToolName::new("slow"),
            model_visible_name: None,
            description: None,
            parameters: None,
            tool_type: tau_proto::ToolType::Function,
            format: None,
            tags: Vec::new(),
            enabled_by_default: true,
            background_support: Some(tau_proto::BackgroundSupport::Instant),
            examples: Vec::new(),
        },
    );

    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-slow"),
        scheduled_test_tool_spec("foreground_slow", tau_proto::BackgroundSupport::Never),
    );
    let parent_cid = ensure_test_user_agent(&mut h);
    let parent_agent_id = h.agent_runtime.agent_registry.agents[&parent_cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    let main_spid: AgentPromptId = test_agent_prompt_id("sp-main-cancel");
    seed_agent_thinking(&mut h, &parent_cid, "sp-main-cancel");
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(main_spid.clone(), parent_cid.clone());
    h.publish_for_agent(
        &parent_cid,
        Event::UiPromptSubmitted(UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: test_session_id("s1"),
            text: "delegate slow work".to_owned(),
            agent_id: tau_proto::AgentId::parse("agent").expect("agent id"),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        }),
    );
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: main_spid,
        agent_id: crate::parse_agent_id(&parent_agent_id),
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "delegate-call-cancel".into(),
            name: ToolName::new("agent_start"),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("main delegate call");

    let mut query = ext_query("q-bg-cancel");
    query.tool_call_id = Some("delegate-call-cancel".into());
    h.handle_start_agent_request(&crate::test_connection_id("conn-delegate"), query)
        .expect("side query");
    let side_cid = ext_query_cid(&h, "q-bg-cancel").expect("side conversation");
    let side_spid = h
        .prompt_coordination
        .prompt_runtime
        .agents
        .iter()
        .find_map(|(spid, prompt_cid)| (prompt_cid == &side_cid).then_some(spid.clone()))
        .expect("side prompt id");
    let side_agent_id = h.agent_runtime.agent_registry.agents[&side_cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: side_spid,
        agent_id: crate::parse_agent_id(&side_agent_id),
        output_items: vec![
            ContextItem::ToolCall(ToolCallItem {
                call_id: "slow-call-cancel".into(),
                name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
            ContextItem::ToolCall(ToolCallItem {
                call_id: "foreground-slow-call-cancel".into(),
                name: ToolName::new("foreground_slow"),
                tool_type: tau_proto::ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
                raw_arguments_json: None,
                responses_envelope: None,
            }),
        ],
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
        usage: None,
        originator: tau_proto::PromptOriginator::Extension {
            name: crate::test_extension_name("core-subagents"),
            query_id: "q-bg-cancel".to_owned(),
        },
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("side tool call");
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&ToolCallId::from("slow-call-cancel")),
        "scheduler placeholder must commit before delegate cancellation"
    );
    let _interceptor = connect_test_tool(&mut h, "delegate-cancel-terminal-interceptor");
    h.handle_extension_event(
        "delegate-cancel-terminal-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_CANCELLED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register delegate cancellation interceptor");

    h.cancel_start_agent_request("q-bg-cancel", &"delegate-call-cancel".into(), false)
        .expect("cancel delegate");
    assert!(
        h.agent_runtime.agent_registry.agents[&side_cid]
            .dispatch
            .terminating
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key("foreground-slow-call-cancel")
    );
    h.handle_extension_event(
        "delegate-cancel-terminal-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit delegate cancellation");
    assert!(
        !h.agent_runtime
            .agent_registry
            .agents
            .contains_key(&side_cid)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key("slow-call-cancel")
    );
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id.as_str() == "slow-call-cancel"
                && error.message == "Tool call canceled"
    )));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolCancelled(cancelled) if cancelled.call_id.as_str() == "slow-call-cancel"
    )));
    assert!(
        !h.tool_routing
            .tool_runtime
            .background_completion_targets
            .contains_key("slow-call-cancel")
    );

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-slow"),
        Event::ToolResultReported(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: "slow-call-cancel".into(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("real output".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::Final,
            originator: tau_proto::PromptOriginator::User,

            display: None,
        }),
    )
    .expect("late tool result is ignored");

    assert!(!event_log_contains(&h, "conn-slow", |event| matches!(
        event,
        Event::ToolBackgroundResult(result) if result.call_id.as_str() == "slow-call-cancel"
    )));
    let parent = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&parent_cid)
        .expect("parent conversation remains live");
    assert!(
        !parent
            .dispatch
            .pending_prompts
            .iter()
            .any(
                |prompt| prompt.text == background_completion_prompt(&"slow-call-cancel".into())
                    && prompt.is_internal()
            )
    );

    h.shutdown().expect("shutdown");
}

#[test]
fn wait_returns_internal_background_error_after_extension_disconnect() {
    // A backgrounded call belongs to its call id, not to a future provider
    // registration. When the extension disconnects, `wait` must consume the
    // synthesized background error immediately instead of hanging.
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _tool_events = connect_test_tool(&mut h, "conn-bg-disconnect");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-disconnect"),
        instant_background_test_tool_spec("slow_disconnect"),
    );

    let cid = ensure_test_user_agent(&mut h);
    let call_id: ToolCallId = "bg-disconnect".into();
    start_background_tool_and_finish_placeholder_turn(
        &mut h,
        &cid,
        call_id.as_str(),
        "slow_disconnect",
    );
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .pending_tool_providers
            .get(&call_id)
            .map(|provider| provider.as_str()),
        Some("conn-bg-disconnect")
    );

    h.handle_disconnect(&crate::test_connection_id("conn-bg-disconnect"));

    let expected = extension_disconnected_background_tool_call_error_message(&call_id);
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id.as_str() == call_id.as_str()
                && error.message == expected
    )));

    let _replacement_events = connect_test_tool(&mut h, "conn-bg-replacement");
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-bg-replacement"),
        instant_background_test_tool_spec("slow_disconnect"),
    );

    let wait_call = AgentToolCall {
        call_ref: None,
        id: "wait-bg-disconnect".into(),
        name: ToolName::new("wait"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("tool_call_id".to_owned()),
            CborValue::Text(call_id.to_string()),
        )]),
    };
    h.handle_wait_tool_call(&cid, &wait_call, ToolName::new("wait"))
        .expect("wait returns disconnected background error");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id.as_str() == "wait-bg-disconnect"
                && completion_receipt_matches(&result.result, call_id.as_str(), "error")
    )));

    h.shutdown().expect("shutdown");
}

/// Rejected bare/background waits are not activating-input timeouts and cannot
/// advance the repeated-timeout advisory counter.
#[test]
fn background_wait_rejections_do_not_count_as_input_timeouts() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let background_id = ToolCallId::from("completed-background-before-timeout");
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(background_id.clone(), cid.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        background_id.clone(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("slow"),
            internal_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.record_wait_tool_request(&background_id);
    h.record_wait_tool_result(
        &ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: background_id.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("running".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::BackgroundPlaceholder,
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::random()),
    );
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: background_id,
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("done".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::random()),
    );
    let mut successful_background_wait = wait_no_args_call("successful-background-wait");
    successful_background_wait.call_ref = Some(tau_proto::ToolCallRef {
        declaration: tau_proto::ObservationId::from_bytes([1; 16]),
        item_index: 0,
    });
    seed_tools_running(&mut h, &cid, vec![successful_background_wait.id.clone()]);
    h.handle_wait_tool_call(&cid, &successful_background_wait, ToolName::new("wait"))
        .expect("consume completed background result");
    for call_id in ["bare-wait-a", "bare-wait-b"] {
        let call = wait_no_args_call(call_id);
        seed_tools_running(&mut h, &cid, vec![call.id.clone()]);
        h.handle_wait_tool_call(&cid, &call, ToolName::new("wait"))
            .expect("reject bare wait without background work");
    }
    let mut call = wait_input_call("first-real-timeout");
    call.call_ref = Some(tau_proto::ToolCallRef {
        declaration: tau_proto::ObservationId::from_bytes([3; 16]),
        item_index: 0,
    });
    seed_tools_running(&mut h, &cid, vec![call.id.clone()]);
    h.handle_wait_tool_call(&cid, &call, ToolName::new("wait"))
        .expect("register input wait");
    h.process_input_wait_deadlines(h.next_input_wait_deadline().expect("input deadline"));
    assert!(event_log_contains_any_source(&h, |event| {
        matches!(
            event,
            Event::ToolResult(result)
                if result.call_id == call.id
                    && matches!(&result.result, CborValue::Map(entries)
                        if entries.len() == 1
                            && entries[0].0 == CborValue::Text("timed_out".to_owned()))
        )
    }));
    h.shutdown().expect("shutdown");
}

/// The combined runtime scheduler chooses the earlier background or input
/// deadline in both directions across independent agents, then advances to the
/// remaining deadline. A wait in the same native round is instead a closure
/// barrier, not permission to publish sibling placeholders early.
#[test]
fn runtime_deadline_scheduler_orders_input_and_background_deadlines() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let input = wait_input_call("wait-input-combined-deadline");
    seed_assistant_tool_round(&mut h, &cid, &[(input.id.as_str(), "wait")]);
    seed_tools_running(&mut h, &cid, vec![input.id.clone()]);
    let session = h.session_runtime.current_session_id.clone();
    let role = h.config.selected_role.clone();
    let first_cid = h.create_durable_user_agent(session.clone(), &role);
    let later_cid = h.create_durable_user_agent(session, &role);
    for (call_id, owner) in [
        (ToolCallId::from("background-deadline-first"), &first_cid),
        (
            ToolCallId::from("background-deadline-after-input"),
            &later_cid,
        ),
    ] {
        let agent_id = durable_agent_id_for_conversation(&h, owner);
        finish_test_agent_context_wait(&mut h, &agent_id);
        seed_assistant_tool_round(&mut h, owner, &[(call_id.as_str(), "slow")]);
        seed_tools_running(&mut h, owner, vec![call_id.clone()]);
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(call_id.clone(), owner.clone());
        h.tool_routing.tool_runtime.pending_tools.insert(
            call_id,
            PendingTool {
                cancellable: true,
                name: ToolName::new("slow"),
                internal_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
    }
    h.handle_wait_tool_call(&cid, &input, ToolName::new("wait"))
        .expect("register input wait");
    let input_deadline = h.next_input_wait_deadline().expect("input deadline");

    let background_call = AgentToolCall {
        call_ref: None,
        id: "background-deadline-first".into(),
        name: ToolName::new("slow"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(Vec::new()),
    };
    h.tool_routing.tool_runtime.tool_turn.push(
        first_cid,
        background_call.clone(),
        tau_proto::BackgroundSupport::MinForegroundSeconds(30),
    );
    let background_start = input_deadline - Duration::from_secs(60);
    h.tool_routing
        .tool_runtime
        .tool_turn
        .pop_dispatchable(background_start)
        .expect("dispatch backgroundable call");
    let background_deadline = background_start + Duration::from_secs(30);
    assert_eq!(h.next_runtime_deadline(), Some(background_deadline));

    h.process_runtime_deadlines_at(background_deadline);
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&background_call.id)
    );

    let later_background_call = AgentToolCall {
        call_ref: None,
        id: "background-deadline-after-input".into(),
        name: ToolName::new("slow"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(Vec::new()),
    };
    h.tool_routing.tool_runtime.tool_turn.push(
        later_cid,
        later_background_call.clone(),
        tau_proto::BackgroundSupport::MinForegroundSeconds(60),
    );
    h.tool_routing
        .tool_runtime
        .tool_turn
        .pop_dispatchable(input_deadline - Duration::from_secs(30))
        .expect("dispatch later backgroundable call");
    let later_background_deadline = input_deadline + Duration::from_secs(30);
    assert_eq!(h.next_runtime_deadline(), Some(input_deadline));
    h.process_runtime_deadlines_at(input_deadline);
    assert_eq!(tool_result_count(&h, input.id.as_str()), 1);
    assert_eq!(h.next_runtime_deadline(), Some(later_background_deadline));
    h.process_runtime_deadlines_at(later_background_deadline);
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&later_background_call.id)
    );
    h.shutdown().expect("shutdown");
}

/// Passive completion/restore context is deliberately not an activation and
/// cannot release an input wait until a separate activating prompt arrives.
#[test]
fn passive_background_notice_does_not_wake_input_wait() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let call = wait_input_call("wait-input-passive");
    seed_tools_running(&mut h, &cid, vec![call.id.clone()]);
    h.handle_wait_tool_call(&cid, &call, ToolName::new("wait"))
        .expect("register input wait");

    let passive_call: ToolCallId = "passive-input-wait-notice".into();
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(passive_call.clone(), cid.clone());
    h.queue_passive_background_completion_prompt(&cid, &passive_call);
    assert_eq!(tool_result_count(&h, call.id.as_str()), 0);

    let durable_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.submit_prompt_to_agent(
        h.session_runtime.current_session_id.clone(),
        &durable_id,
        PendingPrompt::internal("live timer".to_owned()),
    )
    .expect("queue activation");
    assert_eq!(tool_result_count(&h, call.id.as_str()), 1);
    h.shutdown().expect("shutdown");
}

/// An unsuppressed activating background-completion notice may wake an input
/// wait, but the completion itself remains unconsumed for a later bare wait.
#[test]
fn background_completion_wakes_input_wait_without_consuming_result() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let input_call = wait_input_call("wait-input-background");
    seed_tools_running(&mut h, &cid, vec![input_call.id.clone()]);
    h.handle_wait_tool_call(&cid, &input_call, ToolName::new("wait"))
        .expect("register input wait");

    let background_id: ToolCallId = "background-for-input".into();
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(background_id.clone(), cid.clone());
    h.record_wait_background_result(
        &cid,
        tau_proto::ToolBackgroundResult {
            provider_content: Vec::new(),
            captured_output: None,
            call_id: background_id.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("background payload".to_owned()),
            display: None,
            originator: tau_proto::PromptOriginator::User,
        },
        Some(tau_proto::ObservationId::random()),
    );
    h.queue_background_completion_prompt_without_advancing(&cid, &background_id);
    assert_eq!(tool_result_count(&h, input_call.id.as_str()), 1);

    let consume_call = wait_no_args_call("wait-consume-after-input");
    h.handle_wait_tool_call(&cid, &consume_call, ToolName::new("wait"))
        .expect("consume background result");
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id.as_str() == "wait-consume-after-input"
                && cbor_map_text(&result.result, "cause")
                    == Some(background_id.as_str())
    )));
    h.shutdown().expect("shutdown");
}

/// Unloading a side agent must commit cancellation before unload, retire its
/// routing, waits, and completion prompts without transferring them, and ignore
/// late reports without injecting any completion into another agent. A failed
/// child terminal append retains unresolved ownership and runtime routing.
#[test]
fn background_completion_from_removed_side_conversation_is_retired() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    let mut h = echo_harness(&sp).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _ = connect_test_tool(&mut h, "conn-agent");
    let _ = connect_ready_configured_extension(
        &mut h,
        "conn-slow",
        "configured-conn-slow",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-slow"),
        ToolSpec {
            exec_signature: None,
            cancellable: true,
            provider_scope: None,
            name: ToolName::new("slow"),
            model_visible_name: None,
            description: None,
            parameters: None,
            tool_type: tau_proto::ToolType::Function,
            format: None,
            tags: Vec::new(),
            enabled_by_default: true,
            background_support: Some(tau_proto::BackgroundSupport::Instant),
            examples: Vec::new(),
        },
    );
    let parent_cid = ensure_test_user_agent(&mut h);
    h.handle_start_agent_request(
        &crate::test_connection_id("conn-agent"),
        ext_query("q-removed-bg"),
    )
    .expect("side query");
    let side_cid = ext_query_cid(&h, "q-removed-bg").expect("side conversation");
    let side_agent_id = h.agent_runtime.agent_registry.agents[&side_cid]
        .identity
        .agent_id
        .clone()
        .expect("side agent id");
    let call_id: ToolCallId = "removed-slow-call".into();

    h.tool_routing.tool_runtime.pending_tools.insert(
        call_id.clone(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("slow"),
            internal_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call_id.clone(), side_cid.clone());
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(call_id.clone(), side_cid.clone());
    h.tool_routing
        .tool_runtime
        .tool_turn
        .record_unqueued_in_flight(
            side_cid.clone(),
            call_id.clone(),
            ToolTurnCategories::default(),
        );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .begin_backgrounding(&call_id)
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .mark_backgrounded(&call_id)
    );
    h.queue_background_completion_prompt(&side_cid, &call_id);

    h.remove_agent(&side_cid);

    assert!(
        !h.agent_runtime
            .agent_registry
            .agents
            .contains_key(&side_cid)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .tool_agents
            .contains_key(&call_id)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .background_completion_targets
            .contains_key(&call_id)
    );
    let parent = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&parent_cid)
        .expect("parent conversation remains live");
    assert!(
        parent
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&call_id))
    );
    assert!(event_log_contains(
        &h,
        HARNESS_CONNECTION_ID,
        |event| matches!(
            event,
            Event::ToolCancelRequest(request) if request.target_call_id == call_id
        )
    ));
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.call_id == call_id && error.message == "Tool call canceled"
    )));
    assert!(
        event_log_position(&h, |event| {
            matches!(
                event,
                Event::SessionAgentUnloaded(unloaded)
                    if unloaded.agent_id.as_str() == side_agent_id.as_str()
            )
        })
        .is_some()
    );

    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-slow"),
        Event::ToolResultReported(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: call_id.clone(),
            tool_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            result: CborValue::Text("late".to_owned()),
            provider_content: Vec::new(),
            kind: tau_proto::ToolResultKind::Final,
            originator: tau_proto::PromptOriginator::User,
            display: None,
        }),
    )
    .expect("late report is ignored");
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundResult(result) if result.call_id == call_id
    )));
    let parent = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&parent_cid)
        .expect("parent conversation remains live");
    assert!(
        parent
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&call_id))
    );

    h.handle_start_agent_request(
        &crate::test_connection_id("conn-agent"),
        ext_query("q-removed-bg-fault"),
    )
    .expect("fault side query");
    let fault_cid = ext_query_cid(&h, "q-removed-bg-fault").expect("fault side conversation");
    let fault_agent_id = h.agent_runtime.agent_registry.agents[&fault_cid]
        .identity
        .agent_id
        .clone()
        .expect("fault side agent id");
    let fault_call_id: ToolCallId = "removed-slow-call-fault".into();
    h.tool_routing.tool_runtime.pending_tools.insert(
        fault_call_id.clone(),
        PendingTool {
            cancellable: true,
            name: ToolName::new("slow"),
            internal_name: ToolName::new("slow"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(fault_call_id.clone(), fault_cid.clone());
    h.tool_routing
        .tool_runtime
        .background_completion_targets
        .insert(fault_call_id.clone(), fault_cid.clone());
    h.tool_routing
        .tool_runtime
        .tool_turn
        .record_unqueued_in_flight(
            fault_cid.clone(),
            fault_call_id.clone(),
            ToolTurnCategories::default(),
        );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .begin_backgrounding(&fault_call_id)
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .mark_backgrounded(&fault_call_id)
    );
    reject_semantic_admissions(&h, 2);

    h.remove_agent(&fault_cid);

    assert!(
        h.agent_runtime
            .agent_registry
            .agents
            .get(&fault_cid)
            .is_some_and(|agent| agent.dispatch.terminating)
    );
    assert_eq!(
        h.tool_routing.tool_runtime.tool_agents.get(&fault_call_id),
        Some(&fault_cid)
    );
    assert_eq!(
        h.tool_routing
            .tool_runtime
            .background_completion_targets
            .get(&fault_call_id),
        Some(&fault_cid)
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::SessionAgentUnloaded(unloaded)
            if unloaded.agent_id.as_str() == fault_agent_id.as_str()
    )));
    let parent = h
        .agent_runtime
        .agent_registry
        .agents
        .get(&parent_cid)
        .expect("parent remains after failed child terminal");
    assert!(
        parent
            .dispatch
            .pending_prompts
            .iter()
            .all(|prompt| prompt.text != background_completion_prompt(&fault_call_id))
    );
    h.shutdown().expect("shutdown");
}
/// Resume should treat existing background results/errors as terminal. They are
/// replayed into the wait tracker, but no restored interruption error is
/// appended over the real outcome.
#[test]
fn resume_keeps_existing_background_completions() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_background_placeholder(&sp, "finished-bg", "slow_bg");
    seed_background_placeholder(&sp, "failed-bg", "slow_bg");
    seed_background_result(&sp, "finished-bg", "slow_bg", "finished");
    seed_background_error(&sp, "failed-bg", "slow_bg", "real failure");

    let mut h =
        quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");

    assert_eq!(background_result_count(&h, "finished-bg"), 1);
    assert_eq!(background_error_count(&h, "finished-bg"), 0);
    assert_eq!(background_error_count(&h, "failed-bg"), 1);
    assert!(
        ["finished-bg", "failed-bg"].iter().all(|call_id| {
            !h.tool_routing
                .tool_runtime
                .tool_agents
                .contains_key(*call_id)
        }),
        "durable completions must not restore as active tool ownership"
    );
    assert!(
        ["finished-bg", "failed-bg"].iter().all(|call_id| {
            h.tool_routing
                .tool_runtime
                .completed_tool_calls
                .contains(*call_id)
        }),
        "restored terminals retain same-session completion tombstones"
    );
    assert!(!event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolBackgroundError(error)
            if error.message == restored_background_notice(error.call_id.as_str())
    )));

    h.shutdown().expect("shutdown");
}

/// Completed background results restored from the agent log should be
/// available to `wait({})`, not only to exact-id waits.
#[test]
fn resumed_completed_background_result_can_be_consumed_by_no_arg_wait() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_background_placeholder(&sp, "restored-any", "slow_bg");
    seed_background_result(&sp, "restored-any", "slow_bg", "restored output");

    let mut h =
        quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let cid = ensure_test_user_agent(&mut h);
    let source_call = h
        .persisted_tool_call_ref(&cid, &ToolCallId::from("restored-any"))
        .expect("restored declaration occurrence");
    let source_terminal = persisted_background_terminal(&h, &cid, "restored-any");
    assert_eq!(
        h.wait_tool_call_ref(&cid, &ToolCallId::from("restored-any")),
        Some(source_call)
    );
    assert_eq!(
        h.wait_tool_terminal_observation(&cid, &ToolCallId::from("restored-any")),
        Some(source_terminal)
    );
    h.submit_user_prompt(
        test_session_id("s1"),
        "collect restored background".to_owned(),
    )
    .expect("submit first resumed prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: prompt.agent_prompt_id,
        agent_id: prompt.agent_id,
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "wait-restored-any".into(),
            name: ToolName::new("wait"),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("wait on restored completion");

    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id.as_str() == "wait-restored-any"
                && completion_receipt_matches(&result.result, "restored-any", "completed")
    )));

    h.shutdown().expect("shutdown");
}

/// Only a canonical completion receipt removes a restored source from a new
/// wait, even when the receipt is durable in a partially finished tool round.
#[test]
fn resumed_wait_reconstructs_consumption_from_canonical_receipts() {
    use tau_proto::ToolCompletionOutcome::Completed;

    let receipt = |id: &str| tau_proto::tool_completion_receipt(&id.into(), Completed);
    let plural = |ids: &[&str]| {
        CborValue::Map(vec![(
            "results".into(),
            CborValue::Array(ids.iter().map(|id| receipt(id)).collect()),
        )])
    };
    let exact_args = CborValue::Map(vec![("tool_call_id".into(), "a".into())]);
    let plural_args = CborValue::Map(vec![(
        "tool_call_ids".into(),
        CborValue::Array(vec!["b".into(), "a".into()]),
    )]);
    for (cut, args, terminal, native, sibling, sources, expected) in [
        (
            "before",
            exact_args.clone(),
            None,
            true,
            false,
            &["a", "b"][..],
            plural(&["a", "b"]),
        ),
        (
            "interrupted",
            exact_args.clone(),
            Some(CborValue::Map(vec![
                ("interrupted".into(), "partial_tool_output".into()),
                ("cause".into(), "a".into()),
            ])),
            true,
            false,
            &["a", "b"],
            plural(&["a", "b"]),
        ),
        (
            "unattributed receipt",
            exact_args.clone(),
            Some(receipt("a")),
            false,
            false,
            &["a", "b"],
            plural(&["a", "b"]),
        ),
        (
            "committed",
            exact_args.clone(),
            Some(receipt("a")),
            true,
            false,
            &["a", "b"],
            receipt("b"),
        ),
        (
            "partial round",
            exact_args,
            Some(receipt("a")),
            true,
            true,
            &["a", "b"],
            receipt("b"),
        ),
        (
            "plural",
            plural_args,
            Some(plural(&["b", "a"])),
            true,
            false,
            &["a", "b", "c"],
            receipt("c"),
        ),
    ] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        for source in sources {
            seed_background_placeholder(&state, source, "slow_bg");
            seed_background_result(&state, source, "slow_bg", "background output");
        }

        {
            let mut store = project_agent_fixture(&state);
            let mut response = store
                .agent_events("main")
                .expect("read source journal")
                .into_iter()
                .find_map(|record| match record.event {
                    Event::ProviderResponseFinished(response) => Some(response),
                    _ => None,
                })
                .expect("source tool response fixture");
            response.agent_prompt_id = test_agent_prompt_id("prior-wait-prompt");
            let mut calls = vec![("prior-wait", "wait", args)];
            if sibling {
                calls.push(("open-sibling", "slow_bg", CborValue::Map(Vec::new())));
            }
            response.output_items = calls
                .into_iter()
                .map(|(id, name, arguments)| {
                    ContextItem::ToolCall(ToolCallItem {
                        call_id: id.into(),
                        name: ToolName::new(name),
                        tool_type: tau_proto::ToolType::Function,
                        arguments,
                        raw_arguments_json: None,
                        responses_envelope: None,
                    })
                })
                .collect();
            let declaration = store
                .append_agent_event("main", None, Event::ProviderResponseFinished(response))
                .expect("seed wait declaration");
            if native {
                store
                    .append_agent_event(
                        "main",
                        None,
                        Event::AgentToolWaitObserved(tau_proto::AgentToolWaitObserved {
                            wait_call: tau_proto::ToolCallRef {
                                declaration: declaration.observation_id,
                                item_index: 0,
                            },
                            mode: if sources.len() == 3 {
                                tau_proto::ToolWaitMode::ExactAllUnresolved
                            } else {
                                tau_proto::ToolWaitMode::ExactUnresolved
                            },
                        }),
                    )
                    .expect("seed native wait attribution");
            }
            if let Some(result) = terminal {
                store
                    .append_agent_event(
                        "main",
                        None,
                        Event::ProviderToolResult(ToolResult {
                            captured_output: None,
                            presentation: Default::default(),
                            call_id: "prior-wait".into(),
                            tool_name: ToolName::new("wait"),
                            tool_type: tau_proto::ToolType::Function,
                            result,
                            provider_content: Vec::new(),
                            kind: tau_proto::ToolResultKind::Final,
                            originator: tau_proto::PromptOriginator::User,
                            display: None,
                        }),
                    )
                    .expect("seed canonical terminal without a settlement observation");
            }
        }

        let mut h = quiet_provider_harness_for_with_start_reason_storage_mode_and_hook(
            "s1",
            &state,
            tau_proto::SessionStartReason::Resume,
            crate::HarnessStorageMode::Durable,
            sibling.then(|| {
                let hook: crate::harness::BeforeSessionInitHook = Box::new(|h| {
                    connect_test_tool(h, "repair-interceptor");
                    h.handle_extension_event(
                        "repair-interceptor",
                        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                            selectors: vec![EventSelector::Exact(
                                tau_proto::EventName::PROVIDER_TOOL_ERROR,
                            )],
                            priority: InterceptionPriority::new(0),
                        })),
                    )
                    .expect("hold sibling repair");
                });
                hook
            }),
        )
        .expect("resume");
        if sibling {
            assert!(
                h.session_runtime
                    .agent_store
                    .agent("main")
                    .and_then(|tree| tree.pending_terminal_tool_result(&"prior-wait".into()))
                    .is_some(),
                "the wait terminal must still be in the open round after receipt recovery",
            );
            h.handle_extension_event(
                "repair-interceptor",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(None),
                })),
            )
            .expect("release sibling repair");
        }
        h.submit_user_prompt(test_session_id("s1"), "collect unread receipts".to_owned())
            .expect("submit after restore");
        let prompt = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            "post-restore-wait",
            "wait",
            CborValue::Map(Vec::new()),
        ))
        .expect("dispatch bare wait");
        assert!(
            event_log_contains_any_source(&h, |event| matches!(
                event,
                Event::ToolResult(result)
                    if result.call_id.as_str() == "post-restore-wait" && result.result == expected
            )),
            "unexpected receipt after restore cut: {cut}"
        );
        h.shutdown().expect("shutdown");
    }
}

/// Cold restore preserves exact source declaration and terminal identities.
#[test]
fn resumed_completed_background_result_preserves_exact_wait_correlation() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_background_placeholder(&sp, "restored-exact", "slow_bg");
    seed_background_result(&sp, "restored-exact", "slow_bg", "restored output");

    let mut h =
        quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let cid = ensure_test_user_agent(&mut h);
    let source_call = h
        .persisted_tool_call_ref(&cid, &ToolCallId::from("restored-exact"))
        .expect("restored declaration occurrence");
    let source_terminal = persisted_background_terminal(&h, &cid, "restored-exact");
    assert_eq!(
        h.wait_tool_call_ref(&cid, &ToolCallId::from("restored-exact")),
        Some(source_call)
    );
    assert_eq!(
        h.wait_tool_terminal_observation(&cid, &ToolCallId::from("restored-exact")),
        Some(source_terminal)
    );
    h.submit_user_prompt(
        test_session_id("s1"),
        "collect exact restored background".to_owned(),
    )
    .expect("submit resumed prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: prompt.agent_prompt_id,
        agent_id: prompt.agent_id,
        output_items: vec![ContextItem::ToolCall(ToolCallItem {
            call_id: "wait-restored-exact".into(),
            name: ToolName::new("wait"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(vec![(
                CborValue::Text("tool_call_id".into()),
                CborValue::Text("restored-exact".into()),
            )]),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("exact wait on restored completion");

    assert_eq!(
        h.wait_tool_call_ref(&cid, &ToolCallId::from("restored-exact")),
        Some(source_call)
    );
    assert_eq!(
        h.wait_tool_terminal_observation(&cid, &ToolCallId::from("restored-exact")),
        Some(source_terminal)
    );
    h.shutdown().expect("shutdown");
}

/// The restored background error is durable. A later cold resume must observe
/// the existing error and avoid appending a duplicate.
#[test]
fn repeated_resume_does_not_duplicate_background_errors() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_background_placeholder(&sp, "lost-once", "slow_bg");

    {
        let mut h =
            quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
                .expect("first resume");
        assert_eq!(background_error_count(&h, "lost-once"), 1);
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&sp, "s1");

    {
        let mut h =
            quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
                .expect("second resume");
        assert_eq!(background_error_count(&h, "lost-once"), 1);
        h.shutdown().expect("shutdown");
    }
}

/// A provider wait dispatched through the scheduler after its background target
/// completed must retain durable correlation without duplicating source output.
///
/// This protects `SPEC-durable-tool-observation-correlation`.
#[test]
fn scheduler_wait_for_completed_background_call_retains_durable_correlation() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = echo_harness(&state).expect("start");
    h.config.selected_model = Some("test/model".into());

    let _tool_events = connect_ready_configured_extension(
        &mut h,
        "conn-completed-wait-correlation",
        "configured-conn-completed-wait-correlation",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-completed-wait-correlation"),
        instant_background_test_tool_spec("completed_wait_source"),
    );

    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let source_call_id = ToolCallId::from("completed-wait-source");
    start_background_tool_and_finish_placeholder_turn(
        &mut h,
        &cid,
        source_call_id.as_str(),
        "completed_wait_source",
    );
    h.handle_extension_event_inner(
        &crate::test_connection_id("conn-completed-wait-correlation"),
        Event::ToolResultReported(final_tool_result(
            source_call_id.as_str(),
            "completed_wait_source",
            "source-owned output",
        )),
    )
    .expect("complete background source");

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent records");
    let source_terminal = records
        .iter()
        .find_map(|record| {
            matches!(&record.event, Event::ToolBackgroundResult(result)
                if result.call_id == source_call_id)
            .then_some(record.observation_id)
        })
        .expect("source terminal observation");
    let source_call = h
        .wait_tool_call_ref(&cid, &source_call_id)
        .expect("source call reference");

    let wait_call_id = ToolCallId::from("wait-for-completed-source");
    let deadline = h
        .next_notification_delivery_deadline()
        .expect("completion advice");
    h.process_runtime_deadlines_at(deadline);
    let completion_prompt = active_prompt_for(&h, &cid);
    let completion_prompt = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptCreated(prompt) if prompt.agent_prompt_id == completion_prompt => {
                Some(prompt)
            }
            _ => None,
        })
        .expect("background completion prompt");
    h.handle_provider_response_finished(provider_tool_response(
        &completion_prompt,
        wait_call_id.as_str(),
        "wait",
        CborValue::Map(vec![(
            CborValue::Text("tool_call_id".to_owned()),
            CborValue::Text(source_call_id.to_string()),
        )]),
    ))
    .expect("dispatch provider wait");

    let wait_results = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ToolResult(result) if result.call_id == wait_call_id => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(wait_results.len(), 1);
    assert!(completion_receipt_matches(
        &wait_results[0].result,
        "completed-wait-source",
        "completed",
    ));

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent records");
    let wait_call = records
        .iter()
        .find_map(|record| {
            match &record.event {
            Event::ProviderResponseFinished(response)
                if response.output_items.iter().any(|item| {
                    matches!(item, ContextItem::ToolCall(call) if call.call_id == wait_call_id)
                }) =>
            {
                Some(tau_proto::ToolCallRef {
                    declaration: record.observation_id,
                    item_index: 0,
                })
            }
            _ => None,
        }
        })
        .expect("persisted wait declaration");
    let observed = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentToolWaitObserved(observed) => Some((record.observation_id, observed)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(observed.len(), 1);
    let wait_observation = observed[0].0;
    assert_eq!(observed[0].1.wait_call, wait_call);
    assert_eq!(
        observed[0].1.mode,
        tau_proto::ToolWaitMode::Exact {
            target: source_call
        }
    );
    let settled = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentToolWaitSettled(settled) if settled.wait_call == wait_call => Some(settled),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(settled.len(), 1);
    let settled = settled[0];
    assert_eq!(settled.wait_observation, wait_observation);
    assert_eq!(settled.wait_call, wait_call);
    assert_eq!(settled.registration, None);
    assert!(matches!(
        settled.outcome,
        tau_proto::ToolWaitOutcome::CompletionDelivered {
            source_call: delivered_source,
            source_terminal: terminal,
            source_phase: tau_proto::ToolSourcePhase::Background,
            envelope: tau_proto::ToolOutputEnvelope::Identity,
        } if delivered_source == source_call && terminal == source_terminal
    ));

    h.shutdown().expect("flush accepted trace records");
    let mut trace = tau_session_inspect::prepare_agent_trace(
        &state.join("agents"),
        &crate::parse_agent_id(&agent_id),
        tau_session_inspect::DescendantSelection::RootOnly,
        tau_session_inspect::AgentTraceFormat::AgentToolsJsonl(
            tau_session_inspect::AgentTraceMode::Full,
        ),
    )
    .expect("prepare compact trace");
    let mut trace_bytes = Vec::new();
    trace.copy_to(&mut trace_bytes).expect("read compact trace");
    let trace_records = String::from_utf8(trace_bytes)
        .expect("UTF-8 trace")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("trace record"))
        .collect::<Vec<_>>();
    let wait_record = trace_records
        .iter()
        .find(|record| record["call_id"] == wait_call_id.as_str())
        .expect("wait call trace record");
    assert!(wait_record.get("output").is_none());
    assert!(wait_record.get("output_bytes").is_none());
    let settlement_record = trace_records
        .iter()
        .find(|record| {
            record["relationship"] == "wait_settlement"
                && record["wait_call"]["declaration"] == wait_call.declaration.to_string()
                && record["wait_call"]["item_index"] == wait_call.item_index
        })
        .expect("wait settlement trace record");
    assert_eq!(settlement_record["output_ref"], source_terminal.to_string());
}

/// Overflow must reject the whole snapshot, leaving every receipt available
/// to a direct peer FIFO wait and a subsequent maximum-sized provider join.
#[test]
fn bare_wait_limit_never_consumes_a_partial_set() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    for i in 0..=tau_proto::MAX_WAIT_ALL_MEMBERS {
        let id = ToolCallId::from(format!("member-{i}"));
        h.record_wait_tool_call_ref(
            &cid,
            id.clone(),
            tau_proto::ToolCallRef {
                declaration: tau_proto::ObservationId::random(),
                item_index: 0,
            },
        );
        h.record_wait_background_result(
            &cid,
            tau_proto::ToolBackgroundResult {
                provider_content: Vec::new(),
                captured_output: None,
                call_id: id,
                tool_name: ToolName::new("slow"),
                tool_type: tau_proto::ToolType::Function,
                result: CborValue::Null,
                display: None,
                originator: tau_proto::PromptOriginator::User,
            },
            Some(tau_proto::ObservationId::random()),
        );
    }
    h.tool_routing
        .tool_runtime
        .peer_internal_tool_agents
        .insert("single".into(), cid.clone());
    for id in ["overflow", "single", "maximum"] {
        let wait = wait_no_args_call(id);
        h.handle_wait_tool_call(&cid, &wait, ToolName::new("wait"))
            .expect("wait");
    }
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(result) if result.call_id.as_str() == "single"
            && completion_receipt_matches(&result.result, "member-0", "completed")
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolError(error) if error.call_id.as_str() == "overflow"
    )));
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(result) if result.call_id.as_str() == "maximum"
            && matches!(&result.result, CborValue::Map(root)
                if matches!(&root[0].1, CborValue::Array(members)
                    if members.len() == tau_proto::MAX_WAIT_ALL_MEMBERS))
    )));
    h.shutdown().expect("shutdown");
}

/// A wait declared first must join both a prior background call and its
/// foreground siblings without another inference to collect IDs.
#[test]
fn bare_wait_joins_prior_background_and_same_turn_foreground_calls() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let _events = connect_ready_configured_extension(
        &mut h,
        "join-worker",
        "join-worker",
        tau_proto::ClientKind::Tool,
    );
    let connection = crate::test_connection_id("join-worker");
    h.tool_routing
        .registry
        .register(&connection, instant_background_test_tool_spec("earlier"));
    h.tool_routing
        .registry
        .register(&connection, shared_test_tool_spec("sibling"));
    let cid = ensure_test_user_agent(&mut h);
    start_background_tool_and_finish_placeholder_turn(&mut h, &cid, "b", "earlier");
    h.submit_user_prompt(test_session_id("s1"), "join all".to_owned())
        .expect("prompt");
    // Direct peer work shares the route but has no provider declaration.
    let peer: ToolCallId = "peer".into();
    h.tool_routing
        .tool_runtime
        .peer_internal_tool_agents
        .insert(peer.clone(), cid.clone());
    h.tool_routing.tool_runtime.pending_tools.insert(
        peer.clone(),
        PendingTool {
            cancellable: false,
            name: ToolName::new("message"),
            internal_name: ToolName::new("message"),
            tool_type: tau_proto::ToolType::Function,
            provider_media: None,
            image_storage: Default::default(),
        },
    );
    h.record_wait_tool_request(&peer);
    let prompts = |h: &Harness| {
        event_log_events(h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
            .count()
    };
    let before = prompts(&h);
    let prompt = read_nth_prompt_created(&h, before - 1);
    let mut response = provider_tool_response(
        &prompt,
        "join",
        "wait",
        CborValue::Map(vec![("complete_only".into(), true.into())]),
    );
    for id in ["c", "a"] {
        response.output_items.extend(
            provider_tool_response(&prompt, id, "sibling", CborValue::Map(Vec::new())).output_items,
        );
    }
    h.handle_provider_response_finished(response)
        .expect("dispatch batch");
    let dispatch_order: Vec<_> = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(prompt.agent_id.as_str())
        .expect("events")
        .into_iter()
        .filter_map(|record| match record.event {
            Event::AgentToolDispatchObserved(dispatch) => Some(dispatch.call.item_index),
            _ => None,
        })
        .collect();
    assert!(dispatch_order.ends_with(&[1, 2, 0]), "{dispatch_order:?}");
    for (index, id) in ["join", "c", "a"].into_iter().enumerate() {
        assert_eq!(
            h.persisted_tool_call_ref(&cid, &id.into())
                .expect("declaration")
                .item_index as usize,
            index
        );
    }
    for event in [
        Event::ToolResultReported(final_tool_result("c", "sibling", "first")),
        Event::ToolErrorReported(tool_error("a", "sibling", "second")),
        Event::ToolResultReported(final_tool_result("b", "earlier", "last")),
    ] {
        assert_eq!(prompts(&h), before);
        assert!(!event_log_contains_any_source(&h, |event| matches!(event,
            Event::ToolResult(result) if result.call_id.as_str() == "join")));
        h.handle_extension_event_inner(&connection, event)
            .expect("complete member");
    }
    assert_eq!(prompts(&h), before + 1);
    assert!(event_log_contains_any_source(&h, |event| matches!(event,
        Event::ToolResult(result) if result.call_id.as_str() == "join"
            && matches!(&result.result, CborValue::Map(root)
                if matches!(&root[0].1, CborValue::Array(members)
                    if members.len() == 3
                        && completion_receipt_matches(&members[0], "a", "error")
                        && completion_receipt_matches(&members[1], "b", "completed")
                        && completion_receipt_matches(&members[2], "c", "completed")))
    )));
    h.shutdown().expect("shutdown");
}

/// A scheduled plural wait retains request-ordered multi-source durable
/// correlation and projects one payload-free trace relationship per source.
#[test]
fn scheduler_plural_wait_retains_ordered_durable_correlation() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = echo_harness(&state).expect("start");
    h.config.selected_model = Some("test/model".into());
    let _tool_events = connect_ready_configured_extension(
        &mut h,
        "conn-plural-wait-correlation",
        "configured-conn-plural-wait-correlation",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("conn-plural-wait-correlation"),
        instant_background_test_tool_spec("plural_wait_source"),
    );
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let source_a = ToolCallId::from("plural-durable-a");
    let source_b = ToolCallId::from("plural-durable-b");
    let prompt_id = test_agent_prompt_id("sp-plural-durable-sources");
    seed_agent_thinking(&mut h, &cid, prompt_id.as_str());
    h.prompt_coordination
        .prompt_runtime
        .agents
        .insert(prompt_id.clone(), cid.clone());
    h.handle_provider_response_finished(ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: prompt_id,
        agent_id: crate::parse_agent_id(&agent_id),
        output_items: [&source_a, &source_b]
            .into_iter()
            .map(|source| {
                ContextItem::ToolCall(ToolCallItem {
                    call_id: source.clone(),
                    name: ToolName::new("plural_wait_source"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Map(Vec::new()),
                    raw_arguments_json: None,
                    responses_envelope: None,
                })
            })
            .collect(),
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
        usage: None,
        originator: tau_proto::PromptOriginator::User,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    })
    .expect("start plural background sources");
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&source_a)
    );
    assert!(
        h.tool_routing
            .tool_runtime
            .tool_turn
            .is_backgrounded(&source_b)
    );
    let placeholder_followup = active_prompt_for(&h, &cid);
    h.handle_provider_response_finished(provider_text_response(
        &placeholder_followup,
        agent_id.clone(),
        "plural placeholders acknowledged",
    ))
    .expect("finish plural placeholder followup");
    for (source, output) in [(&source_b, "b-output"), (&source_a, "a-output")] {
        h.handle_extension_event_inner(
            &crate::test_connection_id("conn-plural-wait-correlation"),
            Event::ToolResultReported(final_tool_result(
                source.as_str(),
                "plural_wait_source",
                output,
            )),
        )
        .expect("complete plural background source");
    }
    let source_a_ref = h
        .wait_tool_call_ref(&cid, &source_a)
        .expect("source a call reference");
    let source_b_ref = h
        .wait_tool_call_ref(&cid, &source_b)
        .expect("source b call reference");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent records");
    let source_a_terminal = records
        .iter()
        .find_map(|record| {
            matches!(&record.event, Event::ToolBackgroundResult(result)
                if result.call_id == source_a)
            .then_some(record.observation_id)
        })
        .expect("source a terminal");
    let source_b_terminal = records
        .iter()
        .find_map(|record| {
            matches!(&record.event, Event::ToolBackgroundResult(result)
                if result.call_id == source_b)
            .then_some(record.observation_id)
        })
        .expect("source b terminal");

    let wait_call_id = ToolCallId::from("plural-durable-wait");
    let deadline = h
        .next_notification_delivery_deadline()
        .expect("completion advice");
    h.process_runtime_deadlines_at(deadline);
    let completion_prompt = active_prompt_for(&h, &cid);
    let completion_prompt = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptCreated(prompt) if prompt.agent_prompt_id == completion_prompt => {
                Some(prompt)
            }
            _ => None,
        })
        .expect("coalesced background completion prompt");
    h.handle_provider_response_finished(provider_tool_response(
        &completion_prompt,
        wait_call_id.as_str(),
        "wait",
        CborValue::Map(vec![(
            CborValue::Text("tool_call_ids".to_owned()),
            CborValue::Array(vec![
                CborValue::Text(source_a.to_string()),
                CborValue::Text(source_b.to_string()),
            ]),
        )]),
    ))
    .expect("dispatch plural wait");

    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent records");
    let (wait_observation, wait_call) = records
        .iter()
        .find_map(|record| match &record.event {
            Event::AgentToolWaitObserved(observed)
                if observed.mode
                    == (tau_proto::ToolWaitMode::ExactAll {
                        targets: vec![source_a_ref, source_b_ref],
                    }) =>
            {
                Some((record.observation_id, observed.wait_call))
            }
            _ => None,
        })
        .expect("plural wait observation");
    let settled = records
        .iter()
        .find_map(|record| match &record.event {
            Event::AgentToolWaitSettled(settled) if settled.wait_call == wait_call => Some(settled),
            _ => None,
        })
        .expect("plural wait settlement");
    assert_eq!(settled.wait_observation, wait_observation);
    assert!(matches!(
        &settled.outcome,
        tau_proto::ToolWaitOutcome::CompletionsDelivered { sources }
            if sources == &vec![
                tau_proto::WaitDeliveredSource {
                    source_call: source_a_ref,
                    source_terminal: source_a_terminal,
                    source_phase: tau_proto::ToolSourcePhase::Background,
                    envelope: tau_proto::ToolOutputEnvelope::Identity,
                },
                tau_proto::WaitDeliveredSource {
                    source_call: source_b_ref,
                    source_terminal: source_b_terminal,
                    source_phase: tau_proto::ToolSourcePhase::Background,
                    envelope: tau_proto::ToolOutputEnvelope::Identity,
                },
            ]
    ));

    h.shutdown().expect("flush accepted trace records");
    let mut trace = tau_session_inspect::prepare_agent_trace(
        &state.join("agents"),
        &crate::parse_agent_id(&agent_id),
        tau_session_inspect::DescendantSelection::RootOnly,
        tau_session_inspect::AgentTraceFormat::AgentToolsJsonl(
            tau_session_inspect::AgentTraceMode::Full,
        ),
    )
    .expect("prepare compact trace");
    let mut trace_bytes = Vec::new();
    trace.copy_to(&mut trace_bytes).expect("read compact trace");
    let trace_records = String::from_utf8(trace_bytes)
        .expect("UTF-8 trace")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("trace record"))
        .filter(|record| {
            record["relationship"] == "wait_settlement"
                && record["wait_call"]["declaration"] == wait_call.declaration.to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(trace_records.len(), 2);
    assert_eq!(
        trace_records
            .iter()
            .map(|record| {
                record["output_ref"]
                    .as_str()
                    .expect("output ref")
                    .to_owned()
            })
            .collect::<Vec<_>>(),
        vec![source_a_terminal.to_string(), source_b_terminal.to_string(),]
    );
    assert!(
        trace_records
            .iter()
            .all(|record| record.get("output").is_none())
    );
}

/// Regression: restored background notices are owned by the agent whose
/// background call was repaired. A session-level queue let the first prompted
/// agent consume every restored background notice, including notices for other
/// loaded agents in the same session.
#[test]
fn restored_background_notices_are_delivered_to_owning_agent() {
    let td = TempDir::new().expect("tempdir");
    let sp = td.path().join("state");
    seed_background_placeholder_for_agent(&sp, "main", "main-lost-bg", "slow_bg");
    seed_background_placeholder_for_agent(&sp, "side_agent", "side-lost-bg", "slow_bg");

    let mut h =
        quiet_provider_harness_with_start_reason(&sp, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let main_notice = restored_background_notice("main-lost-bg");
    let side_notice = restored_background_notice("side-lost-bg");
    let main_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get("main")
        .cloned()
        .expect("main agent route");
    let side_cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get("side_agent")
        .cloned()
        .expect("side agent route");

    let side_prompts = h.take_pending_restore_prompts_for_user_prompt(&side_cid);
    assert!(
        side_prompts.iter().any(|prompt| prompt.text == side_notice),
        "side agent should receive its own restored background notice"
    );
    assert!(
        side_prompts.iter().all(|prompt| prompt.text != main_notice),
        "side agent must not receive main agent's restored background notice"
    );

    let main_prompts = h.take_pending_restore_prompts_for_user_prompt(&main_cid);
    assert!(
        main_prompts.iter().any(|prompt| prompt.text == main_notice),
        "main agent should still receive its own restored background notice"
    );
    assert!(
        main_prompts.iter().all(|prompt| prompt.text != side_notice),
        "main agent must not receive side agent's restored background notice"
    );

    h.shutdown().expect("shutdown");
}

/// Independently accepted display IDs retain each owner's unread terminal when
/// their histories are loaded into one session and that session resumes cold.
#[test]
fn resumed_independent_background_completions_with_shared_display_id_keep_their_owners() {
    const SHARED_ID: &str = "shared-background";
    const TOOL_NAME: &str = "background_work";

    for exact in [true, false] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let open_session = |session, reason| {
            quiet_provider_harness_for_with_start_reason_and_storage_mode(
                session,
                &state,
                reason,
                crate::HarnessStorageMode::Durable,
            )
            .expect("open session")
        };
        let run_source = |session, failed| {
            let mut h = open_session(session, tau_proto::SessionStartReason::Initial);
            let connection_name = "independent-background-worker";
            let connection = crate::test_connection_id(connection_name);
            let _tool_events = connect_ready_configured_extension(
                &mut h,
                connection_name,
                connection_name,
                tau_proto::ClientKind::Tool,
            );
            h.tool_routing
                .registry
                .register(&connection, instant_background_test_tool_spec(TOOL_NAME));

            let cid = ensure_test_user_agent(&mut h);
            let agent = durable_agent_id_for_conversation(&h, &cid);
            start_background_tool_and_finish_placeholder_turn(&mut h, &cid, SHARED_ID, TOOL_NAME);
            let terminal = if failed {
                Event::ToolErrorReported(tool_error(SHARED_ID, TOOL_NAME, "source failed"))
            } else {
                Event::ToolResultReported(final_tool_result(SHARED_ID, TOOL_NAME, "source done"))
            };
            h.handle_extension_event_inner(&connection, terminal)
                .expect("commit background terminal");
            let call_ref = h
                .persisted_tool_call_ref(&cid, &SHARED_ID.into())
                .expect("provider retained the original display ID");
            let terminal = persisted_background_terminal(&h, &cid, SHARED_ID);
            h.shutdown().expect("flush independent history");
            (agent, call_ref, terminal)
        };

        let (success, success_call, success_terminal) = run_source("source-a", false);
        let (failure, failure_call, failure_terminal) = run_source("source-b", true);
        assert_ne!(success, failure);
        assert_ne!(success_call, failure_call);
        assert_ne!(success_terminal, failure_terminal);

        {
            let mut h = open_session("combined", tau_proto::SessionStartReason::Initial);
            for agent_id in [&success, &failure] {
                let mut agent = Agent::new(
                    agent_id.clone(),
                    h.mint_agent_runtime_incarnation(),
                    h.session_runtime.current_session_id.clone(),
                    tau_proto::PromptOriginator::User,
                    None,
                    None,
                );
                agent.identity.agent_id = Some(agent_id.clone());
                agent.identity.role = Some(h.config.selected_role.clone());
                h.agent_runtime
                    .agent_registry
                    .agents
                    .insert(agent_id.clone(), agent);
                h.ensure_loaded_agent_for_agent(agent_id, agent_id);
            }
            h.shutdown().expect("flush combined session membership");
        }
        wait_for_session_unlock(&state, "combined");

        let mut h = open_session("combined", tau_proto::SessionStartReason::Resume);
        let operator = crate::test_connection_id("receipt-operator");
        let frames = connect_test_client_with_origin(
            &mut h,
            operator.as_str(),
            tau_proto::ClientKind::Ui,
            ConnectionOrigin::Socket,
        );
        let unload = |h: &mut Harness, agent: &AgentId, request_id: &str| {
            let request = tau_proto::UnloadSessionAgent {
                session_id: test_session_id("combined"),
                request_id: request_id.to_owned(),
                agent_id: agent.clone(),
            };
            h.handle_client_message(
                &operator,
                HarnessInputMessage::UnloadSessionAgent(request.clone()),
            )
            .expect("unload request");
            agent_unload::directed_outcome(&frames, &request)
        };
        let suppression = |h: &Harness, cid: &AgentId| {
            h.tool_routing
                .tool_runtime
                .suppressed_background_completion_prompts
                .contains(&(cid.clone(), SHARED_ID.into()))
        };
        let first = success.clone();
        for (agent, source_call, source_terminal, outcome, wait_id) in [
            (
                success,
                success_call,
                success_terminal,
                "completed",
                "wait-success",
            ),
            (
                failure,
                failure_call,
                failure_terminal,
                "error",
                "wait-failure",
            ),
        ] {
            let cid = h.agent_runtime.agent_registry.agent_routes[&agent].clone();
            assert!(h.is_completed_tool_call_for(&cid, &SHARED_ID.into()));
            assert_eq!(
                unload(&mut h, &agent, &format!("before-{wait_id}")),
                Some(tau_proto::UnloadSessionAgentOutcome::AgentBusy)
            );
            h.submit_prompt_to_agent(
                test_session_id("combined"),
                agent.as_str(),
                "collect my background completion".to_owned(),
            )
            .expect("submit to restored owner");
            let prompt_id = active_prompt_for(&h, &cid);
            let prompt = event_log_events(&h)
                .into_iter()
                .find_map(|event| match event {
                    Event::AgentPromptCreated(prompt) if prompt.agent_prompt_id == prompt_id => {
                        Some(prompt)
                    }
                    _ => None,
                })
                .expect("restored owner's prompt");
            let args = if exact {
                vec![("tool_call_id".into(), SHARED_ID.into())]
            } else {
                Vec::new()
            };
            h.handle_provider_response_finished(provider_tool_response(
                &prompt,
                wait_id,
                "wait",
                CborValue::Map(args),
            ))
            .expect("dispatch provider wait");

            assert!(
                event_log_contains_any_source(&h, |event| matches!(
                    event,
                    Event::ToolResult(result)
                        if result.call_id.as_str() == wait_id
                            && completion_receipt_matches(&result.result, SHARED_ID, outcome)
                )),
                "{agent} must receive its own {outcome} receipt (exact: {exact})"
            );
            let wait_call = h
                .persisted_tool_call_ref(&cid, &wait_id.into())
                .expect("persisted wait declaration");
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(agent.as_str())
                .expect("owner's journal");
            let (wait_observation, mode) = records
                .iter()
                .find_map(|record| match &record.event {
                    Event::AgentToolWaitObserved(observed) if observed.wait_call == wait_call => {
                        Some((record.observation_id, &observed.mode))
                    }
                    _ => None,
                })
                .expect("durable wait observation");
            assert_eq!(
                mode,
                &if exact {
                    tau_proto::ToolWaitMode::Exact {
                        target: source_call,
                    }
                } else {
                    tau_proto::ToolWaitMode::NextBackground
                }
            );
            let settlements = records
                .iter()
                .filter_map(|record| match &record.event {
                    Event::AgentToolWaitSettled(settled) if settled.wait_call == wait_call => {
                        Some(settled)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(settlements.len(), 1);
            let settled = settlements[0];
            assert_eq!(settled.wait_observation, wait_observation);
            assert_eq!(
                settled.outcome,
                tau_proto::ToolWaitOutcome::CompletionDelivered {
                    source_call,
                    source_terminal,
                    source_phase: tau_proto::ToolSourcePhase::Background,
                    envelope: tau_proto::ToolOutputEnvelope::Identity,
                }
            );

            let followup = active_prompt_for(&h, &cid);
            h.handle_provider_response_finished(provider_text_response(
                &followup,
                agent.clone(),
                "receipt acknowledged",
            ))
            .expect("finish wait followup");
            if !exact && agent == first {
                // Keep the first consumed bare wait's marker through the second
                // unload.
                assert!(suppression(&h, &cid));
                continue;
            }
            assert_eq!(
                unload(&mut h, &agent, &format!("after-{wait_id}")),
                Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
            );
            assert!(!suppression(&h, &cid));
        }
        if !exact {
            let cid = h.agent_runtime.agent_registry.agent_routes[&first].clone();
            assert!(suppression(&h, &cid));
            assert_eq!(
                unload(&mut h, &first, "after-both"),
                Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
            );
            assert!(!suppression(&h, &cid));
        }
        h.shutdown().expect("shutdown");
    }
}

/// Wait dispatch stays last; pre-dispatch rejection still advances the exact
/// frozen extension's phase, even when a second extension offers barriers.
#[test]
fn response_barriers_count_rejected_declarations_per_connection() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let _peers = ["first", "second"].map(|instance| {
        let peer = connect_ready_configured_extension(
            &mut h,
            instance,
            instance,
            tau_proto::ClientKind::Tool,
        );
        let connection = crate::test_connection_id(instance);
        let mut barrier = shared_test_tool_spec(&format!("{instance}_lock"));
        barrier.tags.push(tau_proto::ToolTag::new(
            tau_proto::RESPONSE_BARRIER_TOOL_TAG,
        ));
        h.tool_routing.registry.register(&connection, barrier);
        h.tool_routing.registry.register(
            &connection,
            shared_test_tool_spec(&format!("{instance}_work")),
        );
        peer
    });
    ensure_test_user_agent(&mut h);
    h.submit_user_prompt(test_session_id("s1"), "batch".to_owned())
        .expect("prompt");
    let prompt = read_nth_prompt_created(&h, 0);
    let mut response = provider_tool_response(&prompt, "join", "wait", CborValue::Map(vec![]));
    for (id, name) in [
        ("a", "first_work"),
        ("a", "first_lock"),
        ("b", "second_work"),
        ("c", "first_work"),
        ("d", "first_lock"),
        ("e", "first_work"),
    ] {
        response
            .output_items
            .extend(provider_tool_response(&prompt, id, name, CborValue::Map(vec![])).output_items);
    }
    h.handle_provider_response_finished(response)
        .expect("dispatch batch");
    let starts = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ToolStarted(start) => Some((
                start.call_id.to_string(),
                start.invocation_policy.response_phase,
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    let declaration = starts[0].1.as_ref().expect("phase").declaration;
    assert_eq!(
        starts
            .iter()
            .map(|(id, phase)| (
                id.as_str(),
                phase.as_ref().map(|p| {
                    assert_eq!(declaration, p.declaration);
                    p.preceding_barriers
                })
            ))
            .collect::<Vec<_>>(),
        [
            ("a", Some(0)),
            ("b", Some(0)),
            ("c", Some(1)),
            ("d", Some(1)),
            ("e", Some(2)),
            ("join", None)
        ]
    );
}

fn plural_arguments(ids: &[&str]) -> CborValue {
    CborValue::Map(vec![(
        "tool_call_ids".into(),
        CborValue::Array(ids.iter().map(|id| CborValue::Text((*id).into())).collect()),
    )])
}

fn hold_plural_terminal(h: &mut Harness, event: tau_proto::EventName) {
    connect_test_tool(h, "terminal-gate");
    h.handle_extension_event(
        "terminal-gate",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(event)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("install terminal gate");
}

fn release_plural_terminal(h: &mut Harness, full: bool) {
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    if full {
        reject_next_semantic_admission(h);
    }
    h.handle_extension_event(
        "terminal-gate",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("approve terminal");
}

fn cancel_plural_turn(h: &mut Harness, cid: &AgentId) {
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(durable_agent_id_for_conversation(h, cid)),
            agent_prompt_id: None,
        },
    );
}

/// Start a native join across an earlier background call and a sibling.
fn start_plural_round(h: &mut Harness, wait: &str, foreground: bool) -> AgentId {
    connect_ready_configured_extension(
        h,
        "join-worker",
        "join-worker",
        tau_proto::ClientKind::Tool,
    );
    let connection = crate::test_connection_id("join-worker");
    h.tool_routing
        .registry
        .register(&connection, instant_background_test_tool_spec("earlier"));
    h.tool_routing.registry.register(
        &connection,
        if foreground {
            shared_test_tool_spec("sibling")
        } else {
            instant_background_test_tool_spec("sibling")
        },
    );
    let cid = ensure_test_user_agent(h);
    start_background_tool_and_finish_placeholder_turn(h, &cid, "first", "earlier");
    h.submit_user_prompt(test_session_id("s1"), "join".to_owned())
        .expect("prompt");
    let prompt = read_nth_prompt_created(
        h,
        event_log_count(h, |e| matches!(e, Event::AgentPromptCreated(_))) - 1,
    );
    let mut response = provider_tool_response(
        &prompt,
        wait,
        "wait",
        plural_arguments(&["first", "middle"]),
    );
    response.output_items.extend(
        provider_tool_response(&prompt, "middle", "sibling", CborValue::Map(Vec::new()))
            .output_items,
    );
    h.handle_provider_response_finished(response)
        .expect("start join");
    h.handle_extension_event_inner(
        &connection,
        Event::ToolResultReported(final_tool_result("first", "earlier", "one")),
    )
    .expect("first");
    assert!(h.wait_completion_is_retained_for_test(&cid, &"first".into()));
    cid
}

#[test]
fn plural_wait_parked_result_owns_turn_cancellation() {
    for full in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = start_plural_round(&mut h, "join", false);
        let id: ToolCallId = "join".into();
        hold_plural_terminal(&mut h, tau_proto::EventName::PROVIDER_TOOL_RESULT);
        h.handle_extension_event_inner(
            &crate::test_connection_id("join-worker"),
            Event::ToolResultReported(final_tool_result("middle", "sibling", "two")),
        )
        .expect("last");
        let expected = h.tool_routing.tool_runtime.pending_wait_settlements[&id]
            .wait_terminal
            .expect("terminal");
        cancel_plural_turn(&mut h, &cid);
        let pending = |h: &Harness| {
            assert!(
                h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_cancel
                    .is_some()
            );
            for source in ["first", "middle"] {
                assert!(h.wait_completion_is_retained_for_test(&cid, &source.into()));
            }
        };
        pending(&h);
        release_plural_terminal(&mut h, full);
        if full {
            pending(&h);
            h.retry_retained_tool_terminals(&cid);
        }
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_cancel
                .is_none()
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(durable_agent_id_for_conversation(&h, &cid).as_str())
            .expect("records");
        assert_eq!(
            records
                .iter()
                .filter(
                    |r| matches!(&r.event, Event::ProviderToolResult(result) if result.call_id == id)
                )
                .map(|r| r.observation_id)
                .collect::<Vec<_>>(),
            vec![expected]
        );
        assert!(
            !records
                .iter()
                .any(|r| matches!(&r.event, Event::ToolCancelled(c) if c.call_id == id))
        );
        assert!(
            !h.tool_routing
                .tool_runtime
                .retained_terminals
                .contains_key(&id)
        );
        check_plural_restoration(h, td.path(), false);
    }
}

fn check_plural_restoration(mut h: Harness, path: &std::path::Path, available: bool) {
    for cold in [false, true] {
        if cold {
            h.shutdown().expect("shutdown");
            drop(h);
            wait_for_session_unlock(path, "s1");
            h = quiet_provider_harness_with_start_reason(
                path,
                tau_proto::SessionStartReason::Resume,
            )
            .expect("resume");
        }
        let cid = ensure_test_user_agent(&mut h);
        for source in ["first", "middle"] {
            assert_eq!(
                h.wait_completion_is_retained_for_test(&cid, &source.into()),
                available,
                "{source} cold={cold}"
            );
        }
    }
    h.shutdown().expect("shutdown");
}

#[test]
fn plural_wait_turn_teardown_precedes_member_cancellation() {
    for (wait, foreground, full) in [
        ("a", false, false),
        ("z", false, false),
        ("z", true, false),
        ("a", false, true),
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = start_plural_round(&mut h, wait, foreground);
        if full {
            hold_plural_terminal(&mut h, tau_proto::EventName::TOOL_CANCELLED);
        }
        cancel_plural_turn(&mut h, &cid);
        if full {
            release_plural_terminal(&mut h, true);
            assert!(
                h.tool_routing
                    .tool_runtime
                    .retained_terminals
                    .contains_key(&ToolCallId::from(wait))
            );
            // The source already committed while cancellation was retained.
            // Neither it nor an activation may settle the claimed wait.
            assert!(h.wait_completion_is_retained_for_test(&cid, &"middle".into()));
            h.activate_waits_for(&cid, tau_proto::ObservationId::random());
            h.retry_retained_tool_terminals(&cid);
        }
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(durable_agent_id_for_conversation(&h, &cid).as_str())
            .expect("records");
        assert_eq!(
            records
                .iter()
                .filter(
                    |r| matches!(&r.event, Event::ToolCancelled(c) if c.call_id.as_str() == wait)
                )
                .count(),
            1
        );
        assert!(!records.iter().any(|r| matches!(
            &r.event,
            Event::ProviderToolResult(result) if result.call_id.as_str() == wait
        )));
        assert!(records.iter().any(|r| matches!(
            &r.event,
            Event::AgentToolWaitSettled(s) if matches!(s.outcome, tau_proto::ToolWaitOutcome::Cancelled)
        )));
        assert!(
            h.tool_routing
                .tool_runtime
                .suppressed_background_completion_prompts
                .is_empty()
        );
        if foreground {
            h.shutdown().expect("shutdown");
        } else {
            assert_eq!(
                h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_prompts
                    .iter()
                    .filter(|p| p.text == background_completion_prompt(&"middle".into())
                        && p.is_passive_background_completion())
                    .count(),
                1
            );
            check_plural_restoration(h, td.path(), true);
        }
    }
}

#[test]
fn plural_wait_direct_peer_commits_only_at_runtime_publication() {
    for delayed in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        connect_ready_configured_extension(
            &mut h,
            "peer-caller",
            "peer-caller",
            tau_proto::ClientKind::Tool,
        );
        let request = |h: &mut Harness, id: &str, arguments| {
            h.handle_extension_event(
                "peer-caller",
                TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
                    event: Box::new(Event::ToolRequest(tau_proto::ToolRequest {
                        call_id: id.into(),
                        tool_name: ToolName::new("wait"),
                        tool_type: tau_proto::ToolType::Function,
                        arguments,
                        agent_id: agent_id.clone(),
                        originator: tau_proto::PromptOriginator::User,
                    })),
                    persist: false,
                })),
            )
            .expect("peer request");
        };
        let finish = |h: &mut Harness, id: &str| {
            h.record_wait_background_result(
                &cid,
                tau_proto::ToolBackgroundResult {
                    provider_content: Vec::new(),
                    captured_output: None,
                    call_id: id.into(),
                    tool_name: ToolName::new("slow"),
                    tool_type: tau_proto::ToolType::Function,
                    result: CborValue::Null,
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                },
                Some(tau_proto::ObservationId::random()),
            );
        };
        for id in ["first", "middle"] {
            h.tool_routing
                .tool_runtime
                .tool_agents
                .insert(id.into(), cid.clone());
            h.tool_routing.tool_runtime.pending_tools.insert(
                id.into(),
                PendingTool {
                    cancellable: true,
                    name: ToolName::new("slow"),
                    internal_name: ToolName::new("slow"),
                    tool_type: tau_proto::ToolType::Function,
                    provider_media: None,
                    image_storage: Default::default(),
                },
            );
            h.record_wait_tool_call_ref(
                &cid,
                id.into(),
                tau_proto::ToolCallRef {
                    declaration: tau_proto::ObservationId::random(),
                    item_index: 0,
                },
            );
            h.record_wait_tool_request(&id.into());
            if !delayed || id == "first" {
                finish(&mut h, id);
            }
        }
        hold_plural_terminal(&mut h, tau_proto::EventName::PROVIDER_TOOL_RESULT);
        request(&mut h, "peer-join", plural_arguments(&["middle", "first"]));
        if delayed {
            finish(&mut h, "middle");
        }
        for source in ["first", "middle"] {
            assert!(h.wait_completion_is_retained_for_test(&cid, &source.into()));
            assert!(
                h.tool_routing
                    .tool_runtime
                    .suppressed_background_completion_prompts
                    .contains(&(cid.clone(), source.into()))
            );
        }
        release_plural_terminal(&mut h, false);
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event, Event::ToolResult(result) if result.call_id.as_str() == "peer-join"
                    && matches!(&result.result, CborValue::Map(root)
                        if matches!(&root[0].1, CborValue::Array(members)
                            if members.len() == 2
                                && completion_receipt_matches(&members[0], "middle", "completed")
                                && completion_receipt_matches(&members[1], "first", "completed")))
            )),
            1
        );
        assert!(
            h.tool_routing
                .tool_runtime
                .suppressed_background_completion_prompts
                .is_empty()
        );
        for source in ["first", "middle"] {
            assert!(!h.wait_completion_is_retained_for_test(&cid, &source.into()));
            let id = format!("exact-{source}");
            request(
                &mut h,
                &id,
                CborValue::Map(vec![(
                    "tool_call_id".into(),
                    CborValue::Text(source.into()),
                )]),
            );
            assert!(event_log_contains_any_source(
                &h,
                |event| matches!(event, Event::ToolError(error) if error.call_id.as_str() == id && error.message == "already-consumed")
            ));
        }
        assert!(
            !h.session_runtime
                .agent_store
                .snapshot_agent_events_for_test(agent_id.as_str())
                .expect("records")
                .iter()
                .any(|r| matches!(&r.event, Event::AgentToolWaitSettled(_)))
        );
        h.shutdown().expect("shutdown");
    }
}

fn assert_passive_member(
    h: &Harness,
    cid: &AgentId,
    id: &ToolCallId,
    call: tau_proto::ToolCallRef,
    terminal: tau_proto::ObservationId,
) {
    assert_eq!(
        h.agent_runtime.agent_registry.agents[cid]
            .dispatch
            .pending_prompts
            .iter()
            .filter(|p| p.is_passive_background_completion()
                && p.delivery_schedule.is_none()
                && p.background_completion
                    .as_ref()
                    .is_some_and(|source| source.call_id == *id
                        && source.source_call == Some(call)
                        && source.source_terminal == Some(terminal)))
            .count(),
        1
    );
}

#[test]
fn plural_wait_passive_notice_survives_message_wake_and_release() {
    for cancel in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let cid = start_plural_round(&mut h, "initial", false);
        cancel_plural_turn(&mut h, &cid);
        let id: ToolCallId = "middle".into();
        let call = h.wait_tool_call_ref(&cid, &id).expect("call");
        let terminal = h
            .wait_tool_terminal_observation(&cid, &id)
            .expect("terminal");
        let recipient_id = durable_agent_id_for_conversation(&h, &cid);
        let wake = |h: &mut Harness, message_id: &str| {
            h.publish_event(
                Some(crate::harness::harness_connection_id()),
                Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                    delivery_delay: None,
                    peer_address: None,
                    intended_recipient: None,
                    route_request: None,
                    peer_review: None,
                    message_id: tau_proto::AgentMessageId::parse(message_id).expect("message id"),
                    sender_id: crate::parse_agent_id("manager"),
                    sender_session_id: None,
                    cli_origin: None,
                    recipient_id: recipient_id.clone(),
                    kind: tau_proto::AgentMessageKind::Message,
                    watch_provider_status: None,
                    watch_work_status: None,
                    watch_long_wait: None,
                    watch_lifecycle: None,
                    sender_notice: None,
                    recipient_notice: None,
                    message: "manager message".to_owned().into(),
                }),
            );
            h.process_notification_delivery_deadlines_at(Instant::now() + Duration::from_secs(180));
        };
        wake(&mut h, "message-only");
        assert_passive_member(&h, &cid, &id, call, terminal);
        let prompt = read_nth_prompt_created(
            &h,
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))) - 1,
        );
        let mut response = provider_tool_response(
            &prompt,
            "second",
            "wait",
            plural_arguments(&["middle", "last"]),
        );
        response.output_items.extend(
            provider_tool_response(&prompt, "last", "sibling", CborValue::Map(Vec::new()))
                .output_items,
        );
        h.handle_provider_response_finished(response)
            .expect("start second join");
        let notice = background_completion_prompt(&id);
        assert!(
            !h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .iter()
                .any(|p| p.text == notice)
        );
        if cancel {
            cancel_plural_turn(&mut h, &cid);
        } else {
            wake(&mut h, "interrupt");
            h.handle_provider_response_finished(provider_text_response(
                &active_prompt_for(&h, &cid),
                recipient_id.clone(),
                "done",
            ))
            .expect("finish message");
        }
        assert_passive_member(&h, &cid, &id, call, terminal);
        assert_eq!(
            agent_event_count(
                &h,
                |e| matches!(e, Event::AgentActivationQueued(a) if a.source_observation == Some(terminal))
            ),
            0
        );
        h.submit_user_prompt(test_session_id("s1"), "continue".to_owned())
            .expect("follow up");
        assert_eq!(
            event_log_count(
                &h,
                |e| matches!(e, Event::AgentPromptSubmitted(p) if p.text == notice)
            ),
            1
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn plural_wait_member_only_cancellation_still_delivers_both_receipts() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    start_plural_round(&mut h, "join", false);
    h.handle_extension_event_inner(
        &crate::test_connection_id("join-worker"),
        Event::ToolCancelledReported(tau_proto::ToolCancelled {
            output: None,
            captured_output: None,
            call_id: "middle".into(),
            tool_name: ToolName::new("sibling"),
            tool_type: tau_proto::ToolType::Function,
            presentation: Default::default(),
            display: None,
        }),
    )
    .expect("cancel source alone");
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event, Event::ToolResult(result) if result.call_id.as_str() == "join"
            && matches!(&result.result, CborValue::Map(root)
                if matches!(&root[0].1, CborValue::Array(members)
                    if members.len() == 2
                        && completion_receipt_matches(&members[0], "first", "completed")
                        && completion_receipt_matches(&members[1], "middle", "canceled")))
    )));
    check_plural_restoration(h, td.path(), false);
}

/// Supply the same prefix and an eligible fake policy on the write and read.
/// The actual response still passes through ordinary publication and dispatch.
fn cache_tool_response(
    h: &mut Harness,
    calls: &[(&str, &str)],
) -> (AgentId, ProviderResponseFinished) {
    use tau_config::settings::{ProviderCacheMaxIdle, ProviderCacheRefresh};

    use crate::provider_cache_residency::{ProviderCacheResidency, tests as fixtures};
    connect_ready_configured_extension(
        h,
        "cache-tools",
        "cache-tools",
        tau_proto::ClientKind::Tool,
    );
    let worker = crate::test_connection_id("cache-tools");
    h.tool_routing
        .registry
        .register(&worker, shared_test_tool_spec("foreground"));
    h.tool_routing
        .registry
        .register(&worker, instant_background_test_tool_spec("background"));
    let cid = ensure_test_user_agent(h);
    h.submit_user_prompt(test_session_id("s1"), "tools".to_owned())
        .expect("prompt");
    let prompt = read_nth_prompt_created(h, 0);
    let provider = crate::test_connection_id("cache-provider");
    let model = fixtures::model("test");
    let mut residency = ProviderCacheResidency::runtime(ProviderCacheRefresh {
        enabled: true,
        max_idle_seconds: ProviderCacheMaxIdle::new(100).expect("idle"),
    });
    let mut write = prompt.clone();
    write.agent_prompt_id = test_agent_prompt_id("initial-write");
    residency.track_prompt(provider.clone(), &write, Some(&model));
    residency.finish_prompt(
        &write.agent_prompt_id,
        true,
        Some(&fixtures::usage(0, 10)),
        false,
    );
    residency.track_prompt(provider, &prompt, Some(&model));
    h.provider_runtime.cache_residency = residency;
    let call = |(id, name): (&str, &str)| {
        provider_tool_response(&prompt, id, name, CborValue::Map(vec![]))
    };
    let mut response = call(calls[0]);
    for entry in &calls[1..] {
        response.output_items.extend(call(*entry).output_items);
    }
    response.usage = Some(fixtures::usage(10, 0));
    (cid, response)
}

#[test]
fn cache_refresh_cancel_does_not_wait_for_terminal_commit() {
    for active in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("harness");
        let provider = connect_ready_configured_extension(
            &mut h,
            "cache-provider",
            "cache-provider",
            tau_proto::ClientKind::Provider,
        );
        let (cid, response) =
            cache_tool_response(&mut h, &[("c1", "background"), ("c2", "foreground")]);
        hold_plural_terminal(&mut h, tau_proto::EventName::TOOL_CANCELLED);
        h.handle_provider_response_finished(response)
            .expect("response");
        assert!(
            h.tool_routing
                .tool_runtime
                .tool_turn
                .is_backgrounded(&"c1".into())
        );
        assert!(h.next_cache_refresh_deadline().is_some());
        h.provider_runtime
            .cache_residency
            .force_scheduled_due_for_test();
        if active {
            h.process_cache_refresh_deadline();
        }
        // A second response on the same provider waits only for capacity.
        use crate::provider_cache_residency::tests as fixtures;
        let residency = &mut h.provider_runtime.cache_residency;
        let connection = crate::test_connection_id("cache-provider");
        let mut other = fixtures::prompt("test", "other-write");
        other.agent_id = crate::parse_agent_id("other");
        for (id, usage) in [
            ("other-write", fixtures::usage(0, 10)),
            ("other-read", fixtures::usage(10, 0)),
        ] {
            other.agent_prompt_id = test_agent_prompt_id(id);
            residency.track_prompt(connection.clone(), &other, Some(&fixtures::model("test")));
            residency.finish_prompt(&other.agent_prompt_id, true, Some(&usage), true);
        }
        residency.attach_tool_window(&other.agent_prompt_id, ["other-call".into()]);
        residency.force_scheduled_due_for_test();
        cancel_plural_turn(&mut h, &cid);
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        let wait_ended = || {
            provider
                .lock()
                .expect("provider")
                .iter()
                .filter_map(|routed| {
                    let HarnessOutputMessage::Deliver(delivery) = &routed.frame else {
                        return None;
                    };
                    match delivery.event.as_ref() {
                        Event::AgentCacheRefreshCancelRequested(cancel)
                            if cancel.reason
                                == tau_proto::ProviderCacheRefreshCancelReason::WaitEnded =>
                        {
                            Some(cancel.refresh_id.clone())
                        }
                        _ => None,
                    }
                })
                .collect::<Vec<_>>()
        };
        let cancellations = wait_ended();
        assert_eq!(cancellations.len(), usize::from(active));
        let residency = &mut h.provider_runtime.cache_residency;
        if active {
            assert!(residency.admit().is_empty(), "cancel retains the slot");
            assert!(residency.finish(&connection, &cancellations[0]));
        }
        let next = residency.admit().pop().expect("shared slot available");
        assert_eq!(next.request.prompt.agent_id, other.agent_id);
        assert!(residency.finish(&connection, &next.request.refresh_id));
        assert!(residency.admit().is_empty());
        release_plural_terminal(&mut h, false);
        assert_eq!(wait_ended(), cancellations);
    }
}

#[test]
fn cache_refresh_pending_cancel_during_response_prevents_admission() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let (cid, response) = cache_tool_response(&mut h, &[("c2", "foreground")]);
    hold_plural_terminal(&mut h, tau_proto::EventName::PROVIDER_RESPONSE_FINISHED);
    let prompt_id = response.agent_prompt_id.clone();
    h.handle_provider_response_finished(response)
        .expect("response");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    assert!(h.provider_runtime.cache_residency.has_candidate(&prompt_id));
    cancel_plural_turn(&mut h, &cid);
    assert!(!h.provider_runtime.cache_residency.has_candidate(&prompt_id));
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_some()
    );
    release_plural_terminal(&mut h, false);
    // Admission rewrites the parked response, erasing its tool effects.
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::ProviderResponseFinished(response) if response.agent_prompt_id == prompt_id
            && response.error.as_deref() == Some("cancelled")
    )));
    h.provider_runtime
        .cache_residency
        .force_scheduled_due_for_test();
    assert_eq!(h.next_cache_refresh_deadline(), None);
    assert!(h.provider_runtime.cache_residency.admit().is_empty());
}

#[test]
fn cache_refresh_pre_rejected_declarations_cannot_hold_a_window() {
    for mixed in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("harness");
        let mut calls = vec![("", "foreground")];
        if mixed {
            calls.push(("good", "foreground"));
        }
        let (_, response) = cache_tool_response(&mut h, &calls);
        hold_plural_terminal(&mut h, tau_proto::EventName::PROVIDER_TOOL_ERROR);
        h.handle_provider_response_finished(response)
            .expect("response");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        assert_eq!(h.next_cache_refresh_deadline().is_some(), mixed);
        if mixed {
            h.observe_tool_backgrounded(&"good".into());
        }
        h.provider_runtime
            .cache_residency
            .force_scheduled_due_for_test();
        assert_eq!(h.next_cache_refresh_deadline(), None);
        assert!(h.provider_runtime.cache_residency.admit().is_empty());
        release_plural_terminal(&mut h, false);
    }
}

#[test]
fn cache_refresh_cancel_excludes_already_retained_tool_terminal() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let (cid, response) = cache_tool_response(&mut h, &[("held", "foreground")]);
    hold_plural_terminal(&mut h, tau_proto::EventName::PROVIDER_TOOL_RESULT);
    h.handle_provider_response_finished(response)
        .expect("response");
    h.handle_extension_event_inner(
        &crate::test_connection_id("cache-tools"),
        Event::ToolResultReported(final_tool_result("held", "foreground", "done")),
    )
    .expect("result");
    release_plural_terminal(&mut h, true);
    assert!(
        h.tool_routing
            .tool_runtime
            .retained_terminals
            .contains_key(&ToolCallId::from("held"))
    );
    assert!(h.next_cache_refresh_deadline().is_some());
    cancel_plural_turn(&mut h, &cid);
    assert_eq!(h.next_cache_refresh_deadline(), None);
    h.retry_retained_tool_terminals(&cid);
    assert_eq!(h.next_cache_refresh_deadline(), None);
}
