//! Ownership during the gap between a failure and its rolling start.
use super::*;

fn intercept(h: &mut Harness, name: tau_proto::EventName) {
    connect_test_tool(h, "rolling-cut");
    h.handle_extension_event(
        "rolling-cut",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(name)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register");
}

fn release(h: &mut Harness) {
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.handle_extension_event(
        "rolling-cut",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
}

fn target_prompts(h: &Harness, id: &tau_proto::AgentId) -> Vec<tau_proto::AgentPromptCreated> {
    event_log_events(h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentPromptCreated(p) if &p.agent_id == id => Some(p),
            _ => None,
        })
        .collect()
}

fn manual(h: &mut Harness) -> (AgentId, tau_proto::AgentId, ToolCallId, tau_proto::AgentId) {
    enable_backend_capacity_compaction(h);
    let caller = ensure_test_user_agent(h);
    let (target, id) = install_manual_compaction_target(h, "rolling-target");
    let call = register_manual_cross_compaction_call(h, &caller, "call-rolling");
    for text in ["prefix", "tail", "last"] {
        append_capacity_history(h, &target, text);
    }
    h.request_agent_tool_compaction(&caller, &call, ToolName::new("agent_compact"), Some(&id));
    assert_eq!(durable_compaction_counts(h, &id), (1, 1, 0, 0));
    (
        target,
        id,
        call.id,
        durable_agent_id_for_conversation(h, &caller),
    )
}

#[test]
fn navigation_retires_rolling_start_before_failure_or_while_retained() {
    for (retained, retreat) in [(false, false), (true, false), (true, true)] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        let (cid, id, call, _) = manual(&mut h);

        let first = target_prompts(&h, &id)[0].clone();
        assert_eq!(
            first.operation,
            tau_proto::PromptOperation::StandaloneCompaction
        );
        let original = h.selected_head_for_agent(&cid).expect("head");
        let navigate = |h: &mut Harness, head| {
            h.publish_for_agent(
                &cid,
                Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                    agent_id: id.clone(),
                    head,
                }),
            )
        };
        if retained {
            intercept(
                &mut h,
                tau_proto::EventName::AGENT_STANDALONE_COMPACTION_STARTED,
            );
        } else {
            intercept(&mut h, tau_proto::EventName::AGENT_HEAD_MOVED);
            navigate(&mut h, tau_proto::AgentHead::Root);
        }
        h.handle_provider_response_finished(if retreat {
            context_overflow_response(&first)
        } else {
            local_summary_length_response(&first, "draft")
        })
        .expect("rolling failure");
        if retained {
            reject_next_semantic_admission(&h);
            release(&mut h);
            assert!(
                h.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .contains_key(&cid)
            );
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(id.as_str())
                .expect("records");
            assert!(matches!(
                tau_core::AgentTree::from_events(id.clone(), &records)
                    .standalone_compaction_recovery(),
                Some(
                    tau_core::StandaloneCompactionRecovery::AwaitingOutputLengthContinuation { .. }
                        | tau_core::StandaloneCompactionRecovery::AwaitingContextRetreat { .. }
                )
            ));
            navigate(&mut h, tau_proto::AgentHead::Root);
            h.retry_pending_agent_publish_completion(&cid);
        } else {
            release(&mut h);
        }
        assert_eq!(
            h.selected_head_for_agent(&cid),
            Some(tau_proto::AgentHead::Root)
        );
        navigate(&mut h, original);
        if !retained {
            release(&mut h);
        }
        assert_eq!(h.selected_head_for_agent(&cid), Some(original));
        assert!(h.inference_compaction_failure(&cid, None).is_some());
        assert_eq!(durable_compaction_counts(&h, &id), (1, 1, 1, 0));
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("records");
        let cold = tau_core::AgentTree::from_events(id.clone(), &records);
        assert!(matches!(
            cold.standalone_compaction_recovery(),
            Some(tau_core::StandaloneCompactionRecovery::Blocked { .. })
        ));
        assert!(matches!(
            cold.manual_compaction_recoveries().as_slice(),
            [tau_core::ManualCompactionRecovery::Started {
                outcome: Some(_),
                ..
            }]
        ));
        assert_eq!(
            event_log_count(
                &h,
                |event| matches!(event,Event::ToolBackgroundError(error) if error.call_id==call)
            ),
            1
        );
        assert_eq!(
            event_log_count(
                &h,
                |event| matches!(event,Event::AgentPromptCreated(p) if p.agent_id==id)
            ),
            1
        );
        assert!(
            h.prompt_coordination
                .compaction_runtime
                .active_manual_starts_is_empty()
        );
        assert!(
            !h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(&cid)
        );
        // A fresh explicit intent can recover on the original branch.
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(&id),
        );
        if retained {
            release(&mut h);
        }
        assert_eq!(durable_compaction_counts(&h, &id), (2, 2, 1, 0));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn manual_tool_retains_precedence_across_mixed_successors() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let (_, id, call, caller_id) = manual(&mut h);
    let caller_outcomes =
        |h: &Harness| durable_background_outcome_counts(h, &caller_id, call.as_str());

    let first = target_prompts(&h, &id)[0].clone();
    assert_eq!(
        first.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    h.handle_provider_response_finished(local_summary_length_response(&first, "draft"))
        .expect("length");
    assert_eq!(caller_outcomes(&h), (0, 0), "after length failure");
    let second = target_prompts(&h, &id)[1].clone();
    h.handle_provider_response_finished(context_overflow_response(&second))
        .expect("retreat");
    assert_eq!(caller_outcomes(&h), (0, 0), "after context retreat");
    let third = target_prompts(&h, &id)[2].clone();
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(&id),
    );
    assert_eq!(durable_compaction_counts(&h, &id), (1, 3, 2, 0));
    h.handle_provider_response_finished(standalone_compaction_success_response(&third, "summary"))
        .expect("success");
    assert_eq!(durable_compaction_counts(&h, &id), (1, 3, 2, 1));
    assert_eq!(caller_outcomes(&h), (1, 0), "after success");
    let tree = h
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("tree");
    let latest = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentCompacted(c) => Some(c.transaction_id),
            _ => None,
        })
        .expect("success");
    assert!(
        tree.automatic_compaction_satisfying_ui_request(&latest)
            .is_none()
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn cancel_owns_parked_rolling_successor() {
    for (park_failure, full, retreat) in [
        (true, false, true),
        (true, true, true),
        (true, false, false),
        (false, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
    ] {
        let td = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        enable_backend_capacity_compaction(&mut h);
        let retry = full && !park_failure;
        if retry {
            connect_ready_configured_extension(
                &mut h,
                "retry-provider",
                "retry-provider",
                tau_proto::ClientKind::Provider,
            );
            h.provider_runtime.model_routes.insert(
                "test/model".into(),
                crate::test_connection_id("retry-provider"),
            );
        }
        let cid = ensure_test_user_agent(&mut h);
        append_capacity_history(&mut h, &cid, "first");
        append_capacity_history(&mut h, &cid, "second");
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("activation".to_owned()))
            .expect("inference");
        let inference = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(context_overflow_response(&inference))
            .expect("recovery");
        let first = read_nth_prompt_created(&h, 1);
        let first = if retry {
            h.handle_extension_event_inner(
                &crate::test_connection_id("retry-provider"),
                Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
                    incomplete_thinking: false,
                    dispatch_to_first_semantic_us: None,
                    agent_prompt_id: first.agent_prompt_id.clone(),
                    agent_id: first.agent_id.clone(),
                    category: tau_proto::ProviderRetryCategory::Transport,
                    retry_after_millis: None,
                    error: Some("connection lost".to_owned()),
                    usage: None,
                    backend: None,
                    provider_response_id: None,
                    ws_pool_delta: None,
                }),
            )
            .expect("retry");
            provider_retry::make_retry_due(&mut h, &cid);
            let next = read_nth_prompt_created(&h, 2);
            assert_ne!(next.agent_prompt_id, first.agent_prompt_id);
            next
        } else {
            first
        };
        intercept(
            &mut h,
            if park_failure && retreat {
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED
            } else if park_failure {
                tau_proto::EventName::AGENT_STANDALONE_COMPACTION_FAILED
            } else {
                tau_proto::EventName::AGENT_STANDALONE_COMPACTION_STARTED
            },
        );
        h.handle_provider_response_finished(if retreat {
            context_overflow_response(&first)
        } else {
            local_summary_length_response(&first, "draft")
        })
        .expect("rolling failure");
        if full {
            reject_next_semantic_admission(&h);
            release(&mut h);
            assert!(
                h.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .contains_key(&cid)
            );
        }
        h.handle_cancel_prompt(
            crate::harness::harness_connection_id(),
            &tau_proto::UiCancelPrompt {
                session_id: test_session_id("s1"),
                target_agent_id: Some(first.agent_id.clone()),
                agent_prompt_id: Some(first.agent_prompt_id.clone()),
            },
        );
        if retreat && park_failure {
            let dispatch = &h.agent_runtime.agent_registry.agents[&cid].dispatch;
            assert_eq!(
                dispatch.in_flight_prompt.as_ref(),
                Some(&first.agent_prompt_id)
            );
            assert_eq!(
                dispatch
                    .pending_cancel
                    .as_ref()
                    .and_then(|pending| pending.agent_prompt_id.as_ref()),
                Some(&first.agent_prompt_id)
            );
        }
        if full {
            h.retry_pending_agent_publish_completion(&cid);
        } else {
            release(&mut h);
        }
        if h.runtime_io.publication.pending_intercept.is_some() {
            release(&mut h);
        }
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_cancel
                .is_none()
        );
        assert_eq!(durable_compaction_counts(&h, &first.agent_id), (0, 2, 2, 0));
        assert_eq!(
            event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
            2 + usize::from(retry)
        );
        assert_eq!(
            event_log_count(
                &h,
                |event| matches!(event,Event::AgentStandaloneCompactionFailed(failed) if failed.reason==tau_proto::StandaloneCompactionFailureReason::Cancelled)
            ),
            1
        );
        assert!(
            !h.agent_runtime
                .agent_watch
                .provider_status
                .get(first.agent_id.as_str())
                .is_some_and(|status| matches!(
                    status.state,
                    tau_proto::AgentWatchProviderState::RecoveringContext { .. }
                ))
        );
        assert!(
            h.prompt_coordination
                .compaction_runtime
                .suppressed_starts_is_empty()
        );
        assert!(matches!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .activation_dispatch,
            ActivationDispatchState::None
        ));
        h.shutdown().expect("shutdown");
    }
}

/// A provider terminal can be queued behind its own accounting publication.
/// Suppression follows the manual tool through the committed successor.
#[test]
fn cancel_deferred_length_failure_settles_manual_tool_once() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let (cid, id, call, _) = manual(&mut h);
    let first = target_prompts(&h, &id)[0].clone();
    intercept(
        &mut h,
        tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED,
    );
    h.handle_provider_response_finished(local_summary_length_response(&first, "draft"))
        .expect("length");
    h.cancel_running_compaction(&cid, &first.agent_prompt_id);
    release(&mut h);
    assert_eq!(durable_compaction_counts(&h, &id), (1, 2, 2, 0));
    assert_eq!(target_prompts(&h, &id).len(), 1);
    assert_eq!(
        event_log_count(
            &h,
            |event| matches!(event,Event::ToolBackgroundError(error) if error.call_id==call)
        ),
        1
    );
    assert!(
        h.prompt_coordination
            .compaction_runtime
            .active_manual_starts_is_empty()
    );
    assert!(
        h.prompt_coordination
            .compaction_runtime
            .suppressed_starts_is_empty()
    );
    h.shutdown().expect("shutdown");
}

/// At the oldest usable prefix there is no successor to settle a UI cancel.
#[test]
fn intercepted_irreducible_rejection_releases_exact_cancel() {
    let td = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    enable_backend_capacity_compaction(&mut h);
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    append_capacity_history(&mut h, &cid, "only");
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(&id),
    );
    let first = read_nth_prompt_created(&h, 0);
    intercept(&mut h, tau_proto::EventName::PROVIDER_RESPONSE_FINISHED);
    h.handle_provider_response_finished(context_overflow_response(&first))
        .expect("rejection");
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(id.clone()),
            agent_prompt_id: Some(first.agent_prompt_id),
        },
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_some()
    );
    release(&mut h);
    assert_eq!(durable_compaction_counts(&h, &id), (1, 1, 1, 0));
    let dispatch = &h.agent_runtime.agent_registry.agents[&cid].dispatch;
    assert!(dispatch.pending_cancel.is_none());
    assert!(dispatch.in_flight_prompt.is_none());
    assert!(
        h.prompt_coordination
            .compaction_runtime
            .active_manual_starts_is_empty()
    );
    h.shutdown().expect("shutdown");
}
