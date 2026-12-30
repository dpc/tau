//! Cold recovery of accepted UI compaction intents.

use super::super::interrupted_inference::install_agent_crash_cut;
use super::*;

/// An accepted UI intent waits for the interrupted call's canonical terminal,
/// then owns the compaction and the one inference still owed after success.
#[test]
fn queued_ui_compaction_waits_for_interrupted_inference_on_restart() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let open = |reason, hook| {
        quiet_standalone_provider_harness_for_with_start_reason_storage_mode_and_hook(
            "s1",
            &state,
            reason,
            crate::HarnessStorageMode::Durable,
            hook,
        )
        .expect("open")
    };
    let mut h = open(tau_proto::SessionStartReason::Initial, None);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    submit_authenticated_ui_prompt(
        &mut h,
        id.clone(),
        "do work",
        tau_proto::PromptMessageClass::User,
    )
    .expect("submit work");
    let old = read_nth_prompt_created(&h, 0).agent_prompt_id;
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(id.as_str()),
    );
    let tree = h
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("agent");
    let requests = tree.manual_compaction_recoveries();
    let [tau_core::ManualCompactionRecovery::Waiting(request)] = requests.as_slice() else {
        panic!("expected one queued UI request")
    };
    let request_id = request.request_id.clone();
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(&state, "s1");

    let mut h = open(
        tau_proto::SessionStartReason::Resume,
        Some(Box::new(|h| {
            connect_test_tool(h, "cold-interceptor");
            h.handle_extension_event(
                "cold-interceptor",
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors: vec![EventSelector::Exact(
                        tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                    )],
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("hold interrupted terminal through startup");
        })),
    );
    let cid = h
        .runtime_agent_id_for_target_agent(Some(id.as_str()))
        .expect("restored agent");
    assert_eq!(
        h.try_start_queued_ui_compaction(&cid),
        crate::harness::provider_closed_boundary::BoundaryOutcome::Blocked(
            crate::harness::provider_closed_boundary::BoundaryBlocker::InterruptedInference
        )
    );
    let held = h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .expect("intercepted terminal");
    assert!(matches!(&held.event, Event::ProviderResponseFinished(r)
        if r.agent_prompt_id == old && r.interrupted_retry));
    h.handle_disconnect(&crate::test_connection_id("cold-interceptor"));
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal");
    let handoff: Vec<_> = records
        .iter()
        .map(|r| &r.event)
        .filter(|e| {
            matches!(
                e,
                Event::ProviderResponseFinished(_) | Event::AgentStandaloneCompactionStarted(_)
            )
        })
        .collect();
    let [
        Event::ProviderResponseFinished(terminal),
        Event::AgentStandaloneCompactionStarted(start),
    ] = handoff.as_slice()
    else {
        panic!("expected one terminal followed by one manual start")
    };
    assert_eq!(terminal.agent_prompt_id, old);
    assert!(terminal.interrupted_retry);
    assert!(
        matches!(&start.trigger, tau_proto::StandaloneCompactionTrigger::ManualUi { request_id: key } if key == &request_id)
    );
    let tx = start.transaction_id.clone();
    let compact = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("compact request"),
    )
    .expect("compact success");

    let assert_successor = |h: &Harness, index| {
        let prompt = read_nth_prompt_created(h, index);
        assert_ne!(prompt.agent_prompt_id, old);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("journal");
        let checkpoints: Vec<_> = records
            .iter()
            .filter_map(|r| match &r.event {
                Event::AgentInferenceDispatchStarted(checkpoint) => Some(checkpoint),
                _ => None,
            })
            .collect();
        assert!(
            matches!(checkpoints.as_slice(), [source, successor] if source.agent_prompt_id == old
            && successor.agent_prompt_id == prompt.agent_prompt_id && successor.transaction_id.as_ref() == Some(&tx))
        );
    };
    assert_successor(&h, 1);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal");
    let success = records
        .iter()
        .position(|r| matches!(&r.event, Event::AgentCompacted(s) if s.transaction_id == tx))
        .expect("manual success");
    let cut = records[..=success].to_vec();
    h.shutdown().expect("shutdown");
    drop(h);
    install_agent_crash_cut(&state, id.as_str(), &cut);
    let mut h = open(tau_proto::SessionStartReason::Resume, None);
    assert_successor(&h, 0);
    assert!(!event_log_events(&h).iter().any(|e| matches!(
        e,
        Event::AgentStandaloneCompactionStarted(_) | Event::ProviderResponseFinished(_)
    )));
    h.shutdown().expect("shutdown");
}

/// An idle agent can own an accepted UI request without any ordinary turn
/// or tool work. The initial UI may request unload before provider discovery.
#[test]
fn operator_unload_preserves_restored_idle_ui_compaction() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let open = |reason, hook| {
        quiet_standalone_provider_harness_for_with_start_reason_storage_mode_and_hook(
            "s1",
            &state,
            reason,
            crate::HarnessStorageMode::Durable,
            hook,
        )
        .expect("open")
    };
    let mut h = open(tau_proto::SessionStartReason::Initial, None);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(id.as_str()),
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal");
    let accepted = records
        .iter()
        .position(|r| matches!(r.event, Event::AgentManualCompactionRequested(_)))
        .expect("accepted UI request");
    h.shutdown().expect("shutdown");
    drop(h);
    install_agent_crash_cut(&state, id.as_str(), &records[..=accepted]);

    let mut resumed = open(
        tau_proto::SessionStartReason::Resume,
        Some(Box::new(move |h| {
            let frames = connect_test_client_with_origin(
                h,
                "operator",
                tau_proto::ClientKind::Ui,
                ConnectionOrigin::Socket,
            );
            let request = agent_unload::request(id);
            agent_unload_storage::request_unload(h, &request);
            assert_eq!(
                agent_unload::directed_outcome(&frames, &request),
                Some(tau_proto::UnloadSessionAgentOutcome::AgentBusy)
            );
        })),
    );
    let prompt = read_nth_prompt_created(&resumed, 0);
    resumed
        .handle_provider_response_finished(
            strict_fake_compact_response(&prompt).expect("compact request"),
        )
        .expect("compact success");
    assert_eq!(
        event_log_count(&resumed, |event| matches!(event, Event::AgentCompacted(_))),
        1
    );
    resumed.shutdown().expect("shutdown");
}

/// Cold restore must not adjudicate model drift until startup has discovered
/// the provider models, even when no role requires startup tools.
#[test]
fn waiting_ui_compaction_replay_uses_discovered_model() {
    for catalog in [
        StandaloneTestCatalog::Present,
        StandaloneTestCatalog::Absent,
        StandaloneTestCatalog::Removed,
    ] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let request_id = tau_proto::CompactionRequestId::parse("cr-waiting").expect("request id");
        let (agent_id, closed_head) = seed_closed_round(&state, &request_id, "test/model");

        let mut resumed = standalone_harness_with_catalog(
            "s1",
            &state,
            tau_proto::SessionStartReason::Resume,
            crate::HarnessStorageMode::Durable,
            Some(Box::new(|h| {
                assert!(event_log_events(h).iter().all(|event| !matches!(
                    event,
                    Event::AgentManualCompactionRequestFailed(_)
                        | Event::AgentStandaloneCompactionStarted(_)
                )));
            })),
            catalog,
        )
        .expect("resume with a provider that advertises test/model at Ready");
        resumed.resume_restored_manual_compactions(); // duplicate readiness must not claim again
        let events = event_log_events(&resumed);
        let starts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::AgentStandaloneCompactionStarted(started)
                    if matches!(&started.trigger, tau_proto::StandaloneCompactionTrigger::ManualUi {
                        request_id: started_id,
                    } if started_id == &request_id) =>
                {
                    Some(started)
                }
                _ => None,
            })
            .collect();
        let failures: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::AgentManualCompactionRequestFailed(failed)
                    if failed.request_id == request_id =>
                {
                    Some(failed)
                }
                _ => None,
            })
            .collect();
        if catalog == StandaloneTestCatalog::Present {
            assert!(failures.is_empty(), "unchanged model failed: {failures:?}");
            assert!(
                matches!(starts.as_slice(), [started]
                    if started.agent_id == agent_id && started.resume_through == Some(closed_head)),
                "manual compaction must inherit the pending tool continuation: {starts:?}"
            );
            let compact = read_nth_prompt_created(&resumed, 0);
            assert_eq!(
                compact.operation,
                tau_proto::PromptOperation::StandaloneCompaction
            );
            resumed
                .handle_provider_response_finished(
                    strict_fake_compact_response(&compact).expect("valid compact request"),
                )
                .expect("complete compaction");
            assert_eq!(
                read_nth_prompt_created(&resumed, 1).operation,
                tau_proto::PromptOperation::Inference
            );
            assert_eq!(
                event_log_count(&resumed, |event| matches!(
                    event,
                    Event::AgentPromptCreated(_)
                )),
                2
            );
        } else {
            assert!(starts.is_empty());
            assert!(matches!(failures.as_slice(), [failed]
                if failed.target_agent_id == agent_id
                    && failed.reason == tau_proto::ManualCompactionRequestFailureReason::ModelChanged));
        }
        resumed.shutdown().expect("shutdown");
    }
}

/// Model rejection owns the boundary through interception and Full. Rechecks
/// cannot start a different transaction if capabilities change before retry.
#[test]
fn rejected_manual_terminal_commits_before_closed_round_checkpoint() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let request_id = tau_proto::CompactionRequestId::parse("cr-rejected-ui").expect("request id");
    let (id, _) = seed_closed_round(&state, &request_id, "test/model");
    let mut h = standalone_harness_with_catalog(
        "s1",
        &state,
        tau_proto::SessionStartReason::Resume,
        crate::HarnessStorageMode::Durable,
        Some(Box::new(|h| {
            h.provider_runtime
                .model_info
                .get_mut(&"test/model".into())
                .expect("registered model")
                .supports_standalone_compaction = false;
            connect_test_tool(h, "fail-interceptor");
            h.handle_extension_event(
                "fail-interceptor",
                TestProtocolItem::Message(TestMessage::Intercept(tau_proto::Intercept {
                    selectors: vec![tau_proto::EventSelector::Exact(
                        tau_proto::EventName::AGENT_MANUAL_COMPACTION_REQUEST_FAILED,
                    )],
                    priority: tau_proto::InterceptionPriority::new(0),
                })),
            )
            .expect("register failure interceptor");
        })),
        StandaloneTestCatalog::Present,
    )
    .expect("resume closed round");
    let cid = h
        .runtime_agent_id_for_target_agent(Some(id.as_str()))
        .expect("restored agent");
    let pass = |h: &mut Harness| {
        h.handle_extension_event(
            "fail-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(tau_proto::InterceptReply {
                action: tau_proto::InterceptAction::Pass(None),
            })),
        )
        .expect("pass failure terminal")
    };
    let blocked = |h: &mut Harness| {
        assert_eq!(
            h.try_start_queued_ui_compaction(&cid),
            crate::harness::provider_closed_boundary::BoundaryOutcome::Blocked(
                crate::harness::provider_closed_boundary::BoundaryBlocker::RetainedPublication
            )
        )
    };
    blocked(&mut h);
    reject_next_semantic_admission(&h);
    pass(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("registered model")
        .supports_standalone_compaction = true;
    blocked(&mut h);
    h.handle_publication_capacity_ready();
    blocked(&mut h);
    assert_eq!(
        event_log_count(&h, |e| matches!(
            e,
            Event::AgentPromptCreated(_) | Event::AgentManualCompactionRequestFailed(_)
        )),
        0
    );
    pass(&mut h);
    let events = event_log_events(&h);
    let relevant: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::AgentManualCompactionRequestFailed(_)
                    | Event::AgentInferenceDispatchStarted(_)
                    | Event::AgentStandaloneCompactionStarted(_)
            )
        })
        .collect();
    assert!(
        matches!(relevant.as_slice(), [Event::AgentManualCompactionRequestFailed(failed), Event::AgentInferenceDispatchStarted(started)] if failed.request_id == request_id && failed.reason == tau_proto::ManualCompactionRequestFailureReason::Unsupported && started.model == tau_proto::ModelId::from("test/model")),
        "{relevant:?}"
    );
    h.shutdown().expect("shutdown");
}

/// Automatic success already owns the replacement when startup only owes the
/// UI request's satisfaction fact.
#[test]
fn waiting_ui_compaction_replay_records_automatic_satisfaction() {
    check_ui_satisfaction(AutomaticOutcome::DirectRestart);
}

#[test]
fn mixed_automatic_successors_satisfy_ui_live_and_after_restart() {
    check_ui_satisfaction(AutomaticOutcome::RollingRestart);
    check_ui_satisfaction(AutomaticOutcome::RollingLive);
}

#[test]
fn mixed_automatic_successors_release_ui_after_final_failure() {
    check_ui_satisfaction(AutomaticOutcome::RollingFailure);
}

enum AutomaticOutcome {
    DirectRestart,
    RollingRestart,
    RollingLive,
    RollingFailure,
}

fn check_ui_satisfaction(outcome: AutomaticOutcome) {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let (request_id, transaction_id);
    {
        let mut h = quiet_standalone_provider_harness_for_with_start_reason_and_storage_mode(
            "s1",
            &state,
            tau_proto::SessionStartReason::Initial,
            crate::HarnessStorageMode::Durable,
        )
        .expect("start");
        let cid = ensure_test_user_agent(&mut h);
        establish_exact_provider_usage(&mut h, &cid, 900);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .standalone_compaction_threshold = Some(tau_proto::TokenCount::new(900));
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("owed activation".to_owned()))
            .expect("start automatic compaction");
        let started = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::AgentStandaloneCompactionStarted(started) => Some(started),
                _ => None,
            })
            .expect("automatic start");
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(started.agent_id.as_str()),
        );
        let tree = h
            .session_runtime
            .agent_store
            .agent(started.agent_id.as_str())
            .expect("agent tree");
        let recoveries = tree.manual_compaction_recoveries();
        let [tau_core::ManualCompactionRecovery::Waiting(request)] = recoveries.as_slice() else {
            panic!("UI intent did not wait for automatic compaction");
        };
        request_id = request.request_id.clone();
        let started = if !matches!(outcome, AutomaticOutcome::DirectRestart) {
            let first = read_nth_prompt_created(&h, 1);
            h.handle_provider_response_finished(
                super::super::compaction_reactive_rolling::local_summary_length_response(
                    &first, "draft",
                ),
            )
            .expect("continue");
            let second = read_nth_prompt_created(&h, 2);
            h.handle_provider_response_finished(context_overflow_response(&second))
                .expect("retreat");
            let starts: Vec<_> = event_log_events(&h)
                .into_iter()
                .filter_map(|event| match event {
                    Event::AgentStandaloneCompactionStarted(start) => Some(start),
                    _ => None,
                })
                .collect();
            assert_eq!(starts.len(), 3);
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(started.agent_id.as_str())
                .expect("records");
            for (i, record) in records.iter().enumerate() {
                if matches!(record.event, Event::AgentStandaloneCompactionFailed(_)) {
                    let cold =
                        tau_core::AgentTree::from_events(started.agent_id.clone(), &records[..=i]);
                    assert!(
                        !cold.manual_ui_compaction_may_follow_automatic(&started.transaction_id)
                    );
                }
            }
            assert!(
                !h.session_runtime
                    .agent_store
                    .agent(started.agent_id.as_str())
                    .expect("live automatic chain")
                    .manual_ui_compaction_may_follow_automatic(&started.transaction_id)
            );
            starts[2].clone()
        } else {
            started
        };
        transaction_id = started.transaction_id.clone();
        if matches!(outcome, AutomaticOutcome::RollingFailure) {
            let third = read_nth_prompt_created(&h, 3);
            let mut failed =
                provider_text_response(&third.agent_prompt_id, third.agent_id, "ignored");
            failed.output_items.clear();
            failed.error = Some("provider failed".to_owned());
            h.handle_provider_response_finished(failed)
                .expect("final failure");
            assert_eq!(
                event_log_count(
                    &h,
                    |event| matches!(event, Event::AgentStandaloneCompactionStarted(start)
                if matches!(&start.trigger, tau_proto::StandaloneCompactionTrigger::ManualUi { request_id: id } if id == &request_id))
                ),
                1
            );
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(started.agent_id.as_str())
                .expect("records");
            let cold = tau_core::AgentTree::from_events(started.agent_id.clone(), &records);
            assert!(matches!(
                cold.manual_compaction_recoveries().as_slice(),
                [tau_core::ManualCompactionRecovery::Started { .. }]
            ));
            h.shutdown().expect("shutdown");
            return;
        }
        if matches!(outcome, AutomaticOutcome::RollingLive) {
            let third = read_nth_prompt_created(&h, 3);
            h.handle_provider_response_finished(standalone_compaction_success_response(
                &third, "summary",
            ))
            .expect("success");
            assert_eq!(
                event_log_count(
                    &h,
                    |event| matches!(event, Event::AgentManualCompactionRequestSatisfied(s) if s.request_id == request_id && s.transaction_id == transaction_id)
                ),
                1
            );
            assert_eq!(
                event_log_count(&h, |event| matches!(
                    event,
                    Event::AgentStandaloneCompactionStarted(_)
                )),
                3
            );
            h.shutdown().expect("shutdown");
            return;
        }
        let suffix_end = h.selected_head_for_agent(&cid).expect("selected head");
        h.session_runtime
            .agent_store
            .append_agent_event_at(
                started.agent_id.as_str(),
                None,
                tau_core::AgentEventParent::InheritHead,
                Event::AgentCompacted(tau_proto::AgentCompacted {
                    effectiveness: None,
                    compaction_input_bytes: None,
                    original_input_tokens: None,
                    compaction_output_tokens: None,
                    agent_id: started.agent_id.clone(),
                    transaction_id: transaction_id.clone(),
                    cut: started.cut,
                    suffix_end,
                    compact_prompt_id: started.compact_prompt_id,
                    model: started.model,
                    operation: tau_proto::PromptOperation::StandaloneCompaction,
                    replacement_window: vec![ContextItem::Message(MessageItem {
                        provider_content: Vec::new(),
                        role: ContextRole::Assistant,
                        content: vec![ContentPart::Text {
                            text: "already compacted".to_owned(),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    })],
                }),
                tau_proto::UnixMicros::new(1),
            )
            .expect("append the automatic boundary without running its live reaction");
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");

    let mut resumed = quiet_standalone_provider_harness_for_with_start_reason_and_storage_mode(
        "s1",
        &state,
        tau_proto::SessionStartReason::Resume,
        crate::HarnessStorageMode::Durable,
    )
    .expect("resume");
    let events = event_log_events(&resumed);
    assert_eq!(events.iter().filter(|event| matches!(event,
        Event::AgentManualCompactionRequestSatisfied(satisfied)
            if satisfied.request_id == request_id && satisfied.transaction_id == transaction_id
    )).count(), 1);
    assert!(events.iter().all(|event| !matches!(
        event,
        Event::AgentManualCompactionRequestFailed(_)
            | Event::AgentPromptCreated(tau_proto::AgentPromptCreated {
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                ..
            })
    )));
    resumed.shutdown().expect("shutdown");
}

/// Persist the crash cut after the result, before either provider successor.
fn seed_closed_round(
    state: &Path,
    request_id: &tau_proto::CompactionRequestId,
    model: &str,
) -> (tau_proto::AgentId, tau_proto::AgentHead) {
    let mut h = quiet_standalone_provider_harness_for_with_start_reason_and_storage_mode(
        "s1",
        state,
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::Durable,
    )
    .expect("start");
    assert!(
        h.required_tool_roles_before_restore()
            .expect("restore prerequisites")
            .is_empty()
    );
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    connect_ready_configured_extension(
        &mut h,
        "work-tool",
        "work-tool",
        tau_proto::ClientKind::Tool,
    );
    h.tool_routing.registry.register(
        &crate::test_connection_id("work-tool"),
        shared_test_tool_spec("do_work"),
    );
    submit_authenticated_ui_prompt(
        &mut h,
        agent_id.clone(),
        "start work",
        tau_proto::PromptMessageClass::User,
    )
    .expect("submit work");
    let first = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &first,
        "work",
        "do_work",
        CborValue::Map(Vec::new()),
    ))
    .expect("start foreground tool");
    let requested_target_head = h.selected_head_for_agent(&cid).expect("target head");
    let store = &mut h.session_runtime.agent_store;
    let target_generation = store
        .agent(agent_id.as_str())
        .expect("agent tree")
        .ordinary_inference_generation();
    let request = tau_proto::AgentManualCompactionRequested {
        request_id: request_id.clone(),
        target_agent_id: agent_id.clone(),
        source: tau_proto::ManualCompactionSource::UiCompact {
            ui_compact: tau_proto::UiManualCompactionSource {
                eligible_automatic_transaction_id: None,
                target_role: h.config.selected_role.clone(),
            },
        },
        requested_target_head,
        target_generation,
        model: model.into(),
    };
    for (i, event) in [
        Event::AgentManualCompactionRequested(request),
        Event::ProviderToolResult(final_tool_result("work", "do_work", "finished")),
    ]
    .into_iter()
    .enumerate()
    {
        store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                tau_core::AgentEventParent::InheritHead,
                event,
                tau_proto::UnixMicros::new(i as u64 + 1),
            )
            .expect("persist the crash cut without running live post-commit reactions");
    }
    let tree = store.agent(agent_id.as_str()).expect("agent tree");
    assert!(matches!(
        tree.manual_compaction_recoveries().as_slice(),
        [tau_core::ManualCompactionRecovery::Waiting(waiting)]
            if &waiting.request_id == request_id
    ));
    assert!(tree.pending_tool_round_continuation().is_some());
    let closed_head = tau_proto::AgentHead::Node(tree.head().expect("closed tool head"));
    h.shutdown().expect("shutdown");
    wait_for_session_unlock(state, "s1");
    (agent_id, closed_head)
}

/// A manual transaction can take custody between interruption of a Continue
/// successor and its retry. Its new cut must not reset the original budget.
#[test]
fn restored_budget_after_manual_compaction_of_interrupted_successor() {
    use crate::harness::tests::lifecycle::response_continuation::partial_response;
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let open = |reason| {
        quiet_standalone_provider_harness_for_with_start_reason_storage_mode_and_hook(
            "s1",
            &state,
            reason,
            crate::HarnessStorageMode::Durable,
            None,
        )
        .expect("open")
    };
    let mut h = open(tau_proto::SessionStartReason::Initial);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let default = tau_proto::ModelId::from("test/model");
    let original = tau_proto::ModelId::from("test/original");
    let mut info = h.provider_runtime.model_info[&default].clone();
    info.id = original.clone();
    let route = h.provider_runtime.model_routes[&default].clone();
    h.provider_runtime.model_info.insert(original.clone(), info);
    h.provider_runtime
        .model_routes
        .insert(original.clone(), route);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some(original.clone());
    submit_authenticated_ui_prompt(
        &mut h,
        id.clone(),
        "do work",
        tau_proto::PromptMessageClass::User,
    )
    .expect("submit");
    let first = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(partial_response(&first))
        .expect("partial");
    assert_eq!(read_nth_prompt_created(&h, 1).model, original);
    h.handle_ui_agent_model_select(
        crate::harness::harness_connection_id(),
        tau_proto::UiAgentModelSelect {
            session_id: test_session_id("s1"),
            target_agent_id: Some(id.clone()),
            model: default.clone(),
        },
    )
    .expect("switch");
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(id.as_str()),
    );
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(&state, "s1");
    let mut h = open(tau_proto::SessionStartReason::Resume);
    let compact = read_nth_prompt_created(&h, 0);
    assert_eq!(compact.model, default);
    h.handle_provider_response_finished(strict_fake_compact_response(&compact).expect("compact"))
        .expect("success");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal");
    let checkpoint = records.iter().position(|r| matches!(&r.event, Event::AgentInferenceDispatchStarted(d) if d.transaction_id.is_some())).expect("post-compact checkpoint");
    h.shutdown().expect("shutdown");
    drop(h);
    install_agent_crash_cut(&state, id.as_str(), &records[..=checkpoint]);
    let mut h = open(tau_proto::SessionStartReason::Resume);
    let retry = read_nth_prompt_created(&h, 0);
    let tree = h
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("agent");
    assert_eq!(
        tree.prompt_started(&retry.agent_prompt_id)
            .expect("retry")
            .outer_turn_id,
        tree.prompt_started(&first.agent_prompt_id)
            .expect("original")
            .outer_turn_id
    );
    assert_eq!(tree.response_continuation_count(), 1);
    h.shutdown().expect("shutdown");
}
