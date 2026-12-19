use super::*;
use crate::agent::PendingPromptSource;

/// Reproduce the Rostra failure chain: a threshold-triggered summary fails,
/// then repeated timer wakes must pause instead of dispatching growing ordinary
/// prompts. Cold restart preserves both the failure and queued activation.
#[test]
fn automatic_compaction_failure_stops_timer_growth_across_restart() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let agent_id;
    {
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        let cid = ensure_test_user_agent(&mut h);
        agent_id = durable_agent_id_for_conversation(&h, &cid);
        let info = h
            .provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model");
        info.supports_compaction = false;
        info.supports_standalone_compaction = true;
        info.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(u64::MAX));
        establish_exact_provider_usage(&mut h, &cid, 147_526);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model")
            .standalone_compaction_threshold = Some(tau_proto::TokenCount::new(75_000));
        assert!(h.schedule_standalone_auto_compaction_for_activation(&cid, true));
        let compact = read_nth_prompt_created(&h, 1);
        let mut error = context_overflow_response(&compact);
        error.failure_kind = Some(tau_proto::ProviderFailureKind::RequestRejected);
        error.error_category = Some(tau_proto::ProviderErrorCategory::PromptFlagged);
        error.error = Some("private provider rejection marker".to_owned());
        h.handle_provider_response_finished(error)
            .expect("terminal failure");
        for index in 0..9 {
            let mut wake = PendingPrompt::internal(format!("timer wake {index}"));
            wake.source = PendingPromptSource::Timer;
            h.dispatch_prompt_for_agent(&cid, wake)
                .expect("accept timer");
            h.drain_publish_idle_dispatches();
            h.try_advance_queue();
        }
        assert_eq!(
            event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
            2
        );
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentStandaloneCompactionFailed(_)
            )),
            1
        );
        let notices: Vec<_> = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::HarnessNotice(notice) => Some(notice.message),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.contains("Inference paused for"))
                .count(),
            1,
            "{notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("Retry with :compact or switch models with :model."))
        );
        for text in [
            "provider failed standalone compaction",
            "standalone compaction failed",
            "private provider rejection marker",
        ] {
            assert!(
                notices.iter().all(|notice| !notice.contains(text)),
                "{notices:?}"
            );
        }
        assert!(h.inference_compaction_failure(&cid, None).is_some());
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");
    let mut h =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("restore");
    let cid = h
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("restored agent");
    h.drain_publish_idle_dispatches();
    h.try_advance_queue();
    assert!(h.dispatch_blocked_for(&cid));
    let (failure, _) = h
        .inference_compaction_failure(&cid, None)
        .expect("restored failure");
    assert_eq!(
        failure.description(),
        "provider flagged prompt under its usage policy"
    );
    assert!(matches!(
        h.agent_runtime.agent_watch.provider_status[agent_id.as_str()].state,
        tau_proto::AgentWatchProviderState::Blocked {
            category: tau_proto::AgentWatchProviderCategory::Compaction
        }
    ));
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("records");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentInferenceDispatchStarted(_)))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record.event, Event::AgentStandaloneCompactionStarted(_)))
            .count(),
        1
    );
    let ui = "late-compaction-ui";
    let delivered = connect_test_client(&mut h, ui, tau_proto::ClientKind::Ui);
    h.complete_subscription(
        &crate::test_connection_id(ui),
        vec![
            EventSelector::Exact(tau_proto::EventName::AGENT_STANDALONE_COMPACTION_FAILED),
            EventSelector::Exact(tau_proto::EventName::HARNESS_NOTICE),
        ],
        Vec::new(),
    )
    .expect("subscribe after cold restart");
    drive_harness_until_history_complete(&mut h);
    let frames = delivered.lock().expect("UI delivery sink");
    let replayed = frames.iter().filter_map(|routed| match &routed.frame {
        HarnessOutputMessage::Deliver(delivery) if delivery.replay => Some(delivery.event.as_ref()),
        _ => None,
    });
    assert_eq!(
        replayed.clone().filter(|event| matches!(
            event, Event::AgentStandaloneCompactionFailed(failed)
                if failed.agent_id == agent_id && failed.transaction_id == failure.transaction_id
                    && failed.error_category == Some(tau_proto::ProviderErrorCategory::PromptFlagged)
        )).count(),
        1
    );
    assert_eq!(
        replayed.filter(|event| matches!(
            event, Event::HarnessNotice(notice)
                if notice.message.contains("Inference paused for")
                    && notice.message.contains("Retry with :compact or switch models with :model.")
        )).count(),
        1
    );
    drop(frames);
    h.shutdown().expect("shutdown restored");
}

/// A legacy open-cut failure remains explicit-only after another model replaces
/// its closed prefix. Recovery must compact that replacement and retain the
/// complete tool round and owed resume branch, including after cold
/// restoration.
#[test]
fn cross_model_replacement_recovers_legacy_failure_without_consuming_tool_suffix() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let agent_id;
    let boundary;
    {
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model")
            .supports_compaction = false;
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model")
            .supports_standalone_compaction = true;
        let cid = ensure_test_user_agent(&mut h);
        agent_id = durable_agent_id_for_conversation(&h, &cid);
        let (prefix, _, results) = seed_historical_open_prefix_failure(&mut h, &cid, "test/model");
        let mut other = h
            .provider_runtime
            .model_info
            .get(&"test/model".into())
            .expect("model")
            .clone();
        other.id = "other/model".into();
        h.provider_runtime
            .model_info
            .insert(other.id.clone(), other);
        let route = h
            .provider_runtime
            .model_routes
            .get(&"test/model".into())
            .expect("route")
            .clone();
        h.provider_runtime
            .model_routes
            .insert("other/model".into(), route);
        let start = tau_proto::AgentStandaloneCompactionStarted {
            agent_id: agent_id.clone(),
            transaction_id: tau_proto::CompactionTransactionId::parse("ct-other-model")
                .expect("id"),
            compact_prompt_id: test_agent_prompt_id("ap-other-model"),
            operation: tau_proto::PromptOperation::StandaloneCompaction,
            cut: prefix,
            resume_through: None,
            model: "other/model".into(),
            originator: tau_proto::PromptOriginator::User,
            supersedes: None,
            trigger: tau_proto::StandaloneCompactionTrigger::Manual,
        };
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("tree")
            .validate_event(&Event::AgentStandaloneCompactionStarted(start.clone()))
            .expect("valid other start");
        h.publish_for_agent(&cid, Event::AgentStandaloneCompactionStarted(start.clone()));
        let compacted = Event::AgentCompacted(tau_proto::AgentCompacted {
            effectiveness: None,
            compaction_input_bytes: None,
            agent_id: agent_id.clone(),
            transaction_id: start.transaction_id,
            compact_prompt_id: start.compact_prompt_id,
            operation: start.operation,
            cut: prefix,
            suffix_end: results,
            model: start.model,
            original_input_tokens: None,
            compaction_output_tokens: None,
            replacement_window: vec![ContextItem::Message(MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::Assistant,
                content: vec![ContentPart::Text {
                    text: "other model summary".to_owned(),
                }],
                phase: None,
                responses_raw_json: None,
            })],
        });
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("tree")
            .validate_event(&compacted)
            .expect("valid other replacement");
        h.publish_for_agent(&cid, compacted);
        boundary = h.selected_head_for_agent(&cid).expect("boundary");
        assert_ne!(
            boundary, results,
            "other model replacement must be admitted"
        );
        assert!(h.durable_recovery_blocks_automatic(
            agent_id.as_str(),
            &"test/model".into(),
            boundary
        ));
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");
    let mut h =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_compaction = false;
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_standalone_compaction = true;
    ensure_test_user_agent(&mut h);
    assert!(h.durable_recovery_blocks_automatic(agent_id.as_str(), &"test/model".into(), boundary));
    let before = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("tree")
        .clone();
    let suffix = before
        .active_provider_window(boundary.as_option())
        .transcript;
    assert_eq!(suffix.len(), 2, "complete call/results round");
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let starts: Vec<_> = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentStandaloneCompactionStarted(start) => Some(start),
            _ => None,
        })
        .collect();
    let recovery = starts.last().expect("recovery");
    assert_eq!(recovery.cut, boundary);
    assert_eq!(
        recovery.supersedes,
        Some(tau_proto::CompactionTransactionId::parse("ct-historical-open-prefix").expect("id"))
    );
    assert_eq!(recovery.resume_through, Some(boundary));
    let compact = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_text_response(
        &compact.agent_prompt_id,
        compact.agent_id,
        "recovered summary",
    ))
    .expect("recovery success");
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("tree");
    let head = tree.head();
    assert_eq!(tree.active_provider_window(head).transcript, suffix);
    assert!(
        tree.unresolved_standalone_compaction_failure(
            &"test/model".into(),
            head.map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node)
        )
        .is_none()
    );
    h.shutdown().expect("shutdown");
}

/// Construct the provider's typed bounded-exhaustion terminal with no output.
fn transient_exhaustion_response(
    prompt: &tau_proto::AgentPromptCreated,
) -> ProviderResponseFinished {
    let mut response = provider_text_response(&prompt.agent_prompt_id, prompt.agent_id.clone(), "");
    response.output_items.clear();
    response.stop_reason = tau_proto::ProviderStopReason::Error;
    response.error = Some("bounded transient attempts exhausted".to_owned());
    response.failure_kind = Some(tau_proto::ProviderFailureKind::TransientCompactionExhausted);
    response.provider_attempt = tau_proto::ProviderAttempt::new(5).expect("attempt");
    response
}

/// Exhausted pre-output work pauses inference until explicit recovery. Repeated
/// ingress cannot manufacture fresh overflow evidence; success clears the
/// failure chain and releases the preserved queue.
#[test]
fn transient_exhaustion_pauses_until_explicit_recovery() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let agent_id;
    {
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        let info = h
            .provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model");
        info.supports_compaction = false;
        info.supports_standalone_compaction = true;
        let cid = ensure_test_user_agent(&mut h);
        agent_id = durable_agent_id_for_conversation(&h, &cid);
        seed_reactive_compaction_prefix(&mut h, &cid);
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(agent_id.as_str()),
        );
        let compact = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(transient_exhaustion_response(&compact))
            .expect("fail compaction");
        for _ in 0..3 {
            h.drain_publish_idle_dispatches();
            assert!(!h.schedule_standalone_auto_compaction(&cid));
        }
        let failed = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::AgentStandaloneCompactionFailed(failed) => Some(failed),
                _ => None,
            })
            .expect("durable failure");
        assert_eq!(
            failed.reason,
            tau_proto::StandaloneCompactionFailureReason::TransientCompactionExhausted
        );
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("new overflow".to_owned()))
            .expect("queue ordinary input");
        for _ in 0..3 {
            h.drain_publish_idle_dispatches();
            h.try_advance_queue();
        }
        assert_eq!(
            event_log_count(&h, |event| matches!(event,
            Event::AgentPromptCreated(prompt) if prompt.operation == tau_proto::PromptOperation::Inference)),
            0
        );
        assert!(h.dispatch_blocked_for(&cid));
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(agent_id.as_str()),
        );
        let events = event_log_events(&h);
        let starts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::AgentStandaloneCompactionStarted(started) => Some(started),
                _ => None,
            })
            .collect();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[1].supersedes.as_ref(), Some(&failed.transaction_id));
        let successor = events
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentPromptCreated(prompt)
                    if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction =>
                {
                    Some(prompt)
                }
                _ => None,
            })
            .next_back()
            .expect("successor");
        h.handle_provider_response_finished(transient_exhaustion_response(&successor))
            .expect("reactive exhaustion");
        let prompts_after_exhaustion =
            event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_)));
        for _ in 0..3 {
            h.reconcile_pending_context_recoveries(true);
            h.drain_publish_idle_dispatches();
        }
        assert_eq!(
            event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
            prompts_after_exhaustion,
            "a failed reactive successor must not redispatch owed inference"
        );
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentStandaloneCompactionStarted(_)
            )),
            2
        );
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("later fresh overflow".to_owned()))
            .expect("queue later input");
        assert!(h.dispatch_blocked_for(&cid));
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(agent_id.as_str()),
        );
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentStandaloneCompactionStarted(_)
            )),
            3
        );
        let successor = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentPromptCreated(prompt)
                    if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction =>
                {
                    Some(prompt)
                }
                _ => None,
            })
            .next_back()
            .expect("later successor");
        h.handle_provider_response_finished(provider_text_response(
            &successor.agent_prompt_id,
            successor.agent_id,
            "small summary",
        ))
        .expect("success");
        h.drain_publish_idle_dispatches();
        h.try_advance_queue();
        let continued = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentPromptCreated(prompt)
                    if prompt.operation == tau_proto::PromptOperation::Inference =>
                {
                    Some(prompt)
                }
                _ => None,
            })
            .next_back()
            .expect("continuation");
        h.handle_provider_response_finished(provider_text_response(
            &continued.agent_prompt_id,
            continued.agent_id,
            "continued",
        ))
        .expect("finish continuation");
        let head = h.selected_head_for_agent(&cid).expect("head");
        assert!(
            h.matching_durable_failed_recovery(agent_id.as_str(), &"test/model".into(), head)
                .is_none()
        );
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");
    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    resumed.reconcile_pending_context_recoveries(true);
    resumed.drain_publish_idle_dispatches();
    assert_eq!(
        loaded_agent_events(&resumed, "s1")
            .iter()
            .filter(|event| matches!(event, Event::AgentStandaloneCompactionStarted(_)))
            .count(),
        3
    );
    resumed.shutdown().expect("shutdown");
}

/// Branch drift permits an unrelated automatic transaction, but returning to
/// the failed branch restores suppression across that success and cold replay;
/// only a successful exact successor clears it.
#[test]
fn automatic_suppression_survives_unrelated_branch_success_and_cold_replay() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let agent_id;
    let failed_head;
    {
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        let info = h
            .provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model");
        info.supports_compaction = false;
        info.supports_standalone_compaction = true;
        info.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(1));
        let cid = ensure_test_user_agent(&mut h);
        agent_id = durable_agent_id_for_conversation(&h, &cid);
        let (_, _, results) = seed_historical_open_prefix_failure(&mut h, &cid, "test/model");
        failed_head = results;

        h.publish_for_agent(
            &cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: agent_id.clone(),
                head: tau_proto::AgentHead::Root,
            }),
        );
        h.publish_for_agent(
            &cid,
            Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                internal_content: None,
                delayed: false,
                inference_activation: false,
                agent_id: agent_id.clone(),
                text: "independent sibling".to_owned(),
                trusted_internal_spans: Vec::new(),
                message_class: tau_proto::PromptMessageClass::User,
                internal_kind: None,
                originator: tau_proto::PromptOriginator::User,
                submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                display_name: None,
                ctx_id: None,
            }),
        );
        {
            let agent = h
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("agent");
            agent.execution.context_input_tokens = Some(tau_proto::TokenCount::new(1_000));
            agent.execution.context_usage_model = Some("test/model".into());
            agent.execution.context_usage_prompt_id =
                Some(test_agent_prompt_id("ap-test-provider-usage"));
            agent.execution.context_usage_head = agent.identity.head;
        }
        assert!(h.schedule_standalone_auto_compaction(&cid));
        let unrelated = read_nth_prompt_created(&h, 0);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .standalone_compaction_threshold = None;
        h.handle_provider_response_finished(provider_text_response(
            &unrelated.agent_prompt_id,
            unrelated.agent_id,
            "sibling summary",
        ))
        .expect("finish unrelated sibling compaction");
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .standalone_compaction_threshold = Some(tau_proto::TokenCount::new(1));

        h.publish_for_agent(
            &cid,
            Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                agent_id: agent_id.clone(),
                head: failed_head,
            }),
        );
        {
            let agent = h
                .agent_runtime
                .agent_registry
                .agents
                .get_mut(&cid)
                .expect("agent");
            agent.execution.context_input_tokens = Some(tau_proto::TokenCount::new(1_000));
            agent.execution.context_usage_model = Some("test/model".into());
            agent.execution.context_usage_prompt_id =
                Some(test_agent_prompt_id("ap-test-provider-usage"));
            agent.execution.context_usage_head = agent.identity.head;
        }
        assert!(!h.schedule_standalone_auto_compaction(&cid));
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");

    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    enable_remote_compaction_for_test_model(&mut resumed);
    let info = resumed
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    info.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(1));
    let cid = resumed
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("restored agent");
    {
        let agent = resumed
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        assert_eq!(
            agent.identity.head.map(tau_proto::AgentHead::Node),
            failed_head.as_option().map(tau_proto::AgentHead::Node)
        );
        agent.execution.context_input_tokens = Some(tau_proto::TokenCount::new(1_000));
        agent.execution.context_usage_model = Some("test/model".into());
        agent.execution.context_usage_prompt_id =
            Some(test_agent_prompt_id("ap-test-provider-usage"));
        agent.execution.context_usage_head = agent.identity.head;
    }
    assert!(!resumed.schedule_standalone_auto_compaction(&cid));
    resumed.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let successor = read_nth_prompt_created(&resumed, 0);
    resumed
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .standalone_compaction_threshold = None;
    resumed
        .handle_provider_response_finished(provider_text_response(
            &successor.agent_prompt_id,
            successor.agent_id,
            "exact successor",
        ))
        .expect("finish exact successor");
    let resumed_inference = read_nth_prompt_created(&resumed, 1);
    resumed
        .handle_provider_response_finished(provider_text_response(
            &resumed_inference.agent_prompt_id,
            resumed_inference.agent_id,
            "owed inference complete",
        ))
        .expect("finish owed inference");
    resumed
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .standalone_compaction_threshold = Some(tau_proto::TokenCount::new(1));
    {
        let agent = resumed
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent");
        agent.execution.context_input_tokens = Some(tau_proto::TokenCount::new(1_000));
        agent.execution.context_usage_model = Some("test/model".into());
        agent.execution.context_usage_prompt_id =
            Some(test_agent_prompt_id("ap-test-provider-usage"));
        agent.execution.context_usage_head = agent.identity.head;
    }
    assert!(resumed.schedule_standalone_auto_compaction(&cid));
    resumed.shutdown().expect("shutdown");
}

/// Reactive overflow planning uses the same durable model-and-branch failure
/// authority as threshold scheduling: an exact match persists no plan, while
/// either branch or provider-qualified-model drift remains eligible.
#[test]
fn reactive_recovery_respects_durable_failure_model_and_branch() {
    #[derive(Clone, Copy, Debug)]
    enum Case {
        Matching,
        BranchDrift,
        ModelDrift,
    }

    for case in [Case::Matching, Case::BranchDrift, Case::ModelDrift] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .supports_standalone_compaction = true;
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        seed_historical_open_prefix_failure(&mut h, &cid, "test/model");

        if matches!(case, Case::BranchDrift) {
            h.publish_for_agent(
                &cid,
                Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                    agent_id: agent_id.clone(),
                    head: tau_proto::AgentHead::Root,
                }),
            );
            h.publish_for_agent(
                &cid,
                Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
                    internal_content: None,
                    delayed: false,
                    inference_activation: false,
                    agent_id: agent_id.clone(),
                    text: "independent reactive branch".to_owned(),
                    trusted_internal_spans: Vec::new(),
                    message_class: tau_proto::PromptMessageClass::User,
                    internal_kind: None,
                    originator: tau_proto::PromptOriginator::User,
                    submission_source: tau_proto::PromptSubmissionSource::HumanUi,
                    display_name: None,
                    ctx_id: None,
                }),
            );
        }
        if matches!(case, Case::ModelDrift) {
            let mut other = h
                .provider_runtime
                .model_info
                .get(&"test/model".into())
                .expect("test model")
                .clone();
            other.id = "other/model".into();
            h.provider_runtime
                .model_info
                .insert(other.id.clone(), other);
            let route = h
                .provider_runtime
                .model_routes
                .get(&"test/model".into())
                .cloned()
                .expect("test route");
            h.provider_runtime
                .model_routes
                .insert("other/model".into(), route);
            h.config.selected_model = Some("other/model".into());
        }
        if !matches!(case, Case::Matching) {
            let agent = &h.agent_runtime.agent_registry.agents[&cid];
            let selected_model = h.model_for_agent_role(agent).expect("selected model");
            let current_head = agent
                .identity
                .head
                .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
            assert!(
                !h.durable_recovery_blocks_automatic(
                    agent_id.as_str(),
                    &selected_model,
                    current_head
                ),
                "drift must make the old failure inapplicable: {case:?}"
            );
        }

        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("overflow".to_owned()))
            .expect("dispatch inference");
        if matches!(case, Case::Matching) {
            assert!(h.dispatch_blocked_for(&cid));
            assert_eq!(
                event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
                1
            );
            h.shutdown().expect("shutdown paused target");
            continue;
        }
        let inference = read_nth_prompt_created(&h, 1);
        h.handle_provider_response_finished(context_overflow_response(&inference))
            .expect("handle overflow");
        let starts = event_log_events(&h)
            .into_iter()
            .filter(|event| matches!(event, Event::AgentStandaloneCompactionStarted(_)))
            .count();
        if matches!(case, Case::Matching) {
            assert_eq!(starts, 1, "matching failure must not persist a new plan");
            assert_eq!(
                event_log_events(&h)
                    .into_iter()
                    .filter(|event| matches!(
                        event,
                        Event::AgentPromptCreated(prompt)
                            if prompt.operation
                                == tau_proto::PromptOperation::StandaloneCompaction
                    ))
                    .count(),
                1
            );
        } else {
            let finished = event_log_events(&h)
                .into_iter()
                .find_map(|event| match event {
                    Event::ProviderResponseFinished(finished)
                        if finished.agent_prompt_id == inference.agent_prompt_id =>
                    {
                        Some(finished)
                    }
                    _ => None,
                });
            assert_eq!(
                starts, 2,
                "drift must preserve reactive eligibility: {case:?}, terminal={finished:?}"
            );
            assert_eq!(
                read_nth_prompt_created(&h, 2).operation,
                tau_proto::PromptOperation::StandaloneCompaction
            );
        }
        h.shutdown().expect("shutdown");
    }
}

/// A legacy replay log may contain a reactive plan committed before durable
/// failure suppression was enforced. Cold reconciliation claims it once with a
/// local terminal failure, never dispatches provider work, and a second restart
/// adds nothing.
#[test]
fn reactive_replay_terminalizes_plan_suppressed_by_prior_failure_once() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let agent_id;
    {
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .supports_standalone_compaction = true;
        let cid = ensure_test_user_agent(&mut h);
        agent_id = durable_agent_id_for_conversation(&h, &cid);
        seed_historical_open_prefix_failure(&mut h, &cid, "test/model");
        let through = h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .head
            .map(tau_proto::AgentHead::Node)
            .expect("head");
        let prompt_id = test_agent_prompt_id("ap-legacy-suppressed-reactive");
        h.session_runtime
            .agent_store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                tau_core::AgentEventParent::InheritHead,
                Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                    output_length_continuation: None,
                    agent_id: agent_id.clone(),
                    transaction_id: None,
                    agent_prompt_id: prompt_id.clone(),
                    through,
                    model: "test/model".into(),
                    operation: tau_proto::PromptOperation::Inference,
                    activation_cut: tau_proto::AgentHead::Root,
                }),
                tau_proto::UnixMicros::now(),
            )
            .expect("append legacy checkpoint");
        h.session_runtime
            .agent_store
            .append_agent_event_at(
                agent_id.as_str(),
                None,
                tau_core::AgentEventParent::InheritHead,
                Event::ProviderResponseFinished(ProviderResponseFinished {
                    dispatch_to_first_semantic_us: None,
                    compaction_input_bytes: None,
                    error_category: None,
                    automatic_compaction_decision: None,
                    output_length_disposition: tau_proto::OutputLengthDisposition::None,
                    estimated_api_cost_rates: None,
                    estimated_api_cost_increment: None,
                    agent_prompt_id: prompt_id,
                    agent_id: agent_id.clone(),
                    output_items: Vec::new(),
                    stop_reason: tau_proto::ProviderStopReason::Error,
                    error: Some("legacy planned overflow".to_owned()),
                    failure_kind: Some(tau_proto::ProviderFailureKind::ContextWindowExceeded),
                    context_limit_telemetry: None,
                    interrupted_retry: false,
                    accepted_trailer_text: Vec::new(),
                    full_tool_call_displays: Vec::new(),
                    streamed_tool_items: Vec::new(),
                    final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
                    recovery_disposition:
                        tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned,
                    originator: tau_proto::PromptOriginator::User,
                    usage: None,
                    compaction_original_input_tokens: None,
                    compaction_output_tokens: None,
                    backend: None,
                    provider_attempt: Default::default(),
                    provider_response_id: None,
                    ws_pool_delta: None,
                }),
                tau_proto::UnixMicros::now(),
            )
            .expect("append legacy plan");
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");

    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    enable_remote_compaction_for_test_model(&mut resumed);
    resumed.reconcile_pending_context_recoveries(true);
    resumed.drain_publish_idle_dispatches();
    let records = loaded_agent_events(&resumed, "s1");
    let local_starts = records
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::AgentStandaloneCompactionStarted(started)
                    if matches!(
                        started.trigger,
                        tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow { .. }
                    )
            )
        })
        .count();
    let local_failures = records
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::AgentStandaloneCompactionFailed(failed)
                    if failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch
            )
        })
        .count();
    assert_eq!(local_starts, 1);
    assert_eq!(local_failures, 1);
    assert!(
        !event_log_events(&resumed).into_iter().any(|event| matches!(
            event,
            Event::AgentPromptCreated(prompt)
                if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
        ))
    );
    let resumed_cid = resumed
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("restored agent");
    let current_head = resumed.agent_runtime.agent_registry.agents[&resumed_cid]
        .identity
        .head
        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
    let local_transaction_id = records
        .iter()
        .find_map(|event| match event {
            Event::AgentStandaloneCompactionStarted(started)
                if matches!(
                    started.trigger,
                    tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow { .. }
                ) =>
            {
                Some(started.transaction_id.clone())
            }
            _ => None,
        })
        .expect("local legacy claim");
    let successor_id =
        tau_proto::CompactionTransactionId::parse("ct-legacy-explicit-success").expect("id");
    let successor_prompt_id = test_agent_prompt_id("ap-legacy-explicit-success");
    resumed
        .session_runtime
        .agent_store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
                agent_id: agent_id.clone(),
                transaction_id: successor_id.clone(),
                compact_prompt_id: successor_prompt_id.clone(),
                cut: tau_proto::AgentHead::Root,
                resume_through: Some(current_head),
                model: "test/model".into(),
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                originator: tau_proto::PromptOriginator::User,
                supersedes: Some(local_transaction_id),
                trigger: tau_proto::StandaloneCompactionTrigger::Manual,
            }),
            tau_proto::UnixMicros::now(),
        )
        .expect("append explicit successor");
    resumed
        .session_runtime
        .agent_store
        .append_agent_event_at(
            agent_id.as_str(),
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentCompacted(tau_proto::AgentCompacted {
                effectiveness: None,
                compaction_input_bytes: None,
                original_input_tokens: None,
                compaction_output_tokens: None,
                agent_id: agent_id.clone(),
                transaction_id: successor_id,
                cut: tau_proto::AgentHead::Root,
                suffix_end: current_head,
                compact_prompt_id: successor_prompt_id,
                model: "test/model".into(),
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                replacement_window: vec![ContextItem::Message(MessageItem {
                    provider_content: Vec::new(),
                    role: ContextRole::Assistant,
                    content: vec![ContentPart::Text {
                        text: "legacy chain recovered".to_owned(),
                    }],
                    phase: None,
                    responses_raw_json: None,
                })],
            }),
            tau_proto::UnixMicros::now(),
        )
        .expect("append explicit success");
    let current_head = resumed
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .and_then(tau_core::AgentTree::head)
        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
    let unresolved = resumed
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("restored tree")
        .unresolved_standalone_compaction_failure(&"test/model".into(), current_head);
    assert!(
        unresolved.is_none(),
        "one explicit success must clear the represented chain: {unresolved:?}"
    );
    resumed.shutdown().expect("shutdown");
    drop(resumed);
    wait_for_session_unlock(&state, "s1");

    let mut reopened =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("second resume");
    enable_remote_compaction_for_test_model(&mut reopened);
    reopened.reconcile_pending_context_recoveries(true);
    reopened.drain_publish_idle_dispatches();
    let reopened_records = loaded_agent_events(&reopened, "s1");
    assert_eq!(
        reopened_records
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentStandaloneCompactionStarted(started)
                    if matches!(
                        started.trigger,
                        tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow { .. }
                    )
            ))
            .count(),
        local_starts
    );
    assert_eq!(
        reopened_records
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentStandaloneCompactionFailed(failed)
                    if failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch
            ))
            .count(),
        local_failures
    );
    let reopened_cid = reopened
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("reopened agent");
    let reopened_head = reopened.agent_runtime.agent_registry.agents[&reopened_cid]
        .identity
        .head
        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
    assert!(
        reopened
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("reopened tree")
            .unresolved_standalone_compaction_failure(&"test/model".into(), reopened_head)
            .is_none()
    );
    reopened.shutdown().expect("shutdown");
}

fn before_inference_policy(h: &mut Harness) -> AgentId {
    enable_remote_compaction_for_test_model(h);
    let cid = ensure_test_user_agent(h);
    establish_exact_provider_usage(h, &cid, 100);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_standalone_compaction = true;
    info.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(u64::MAX));
    let role = h
        .config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("selected role");

    role.compactions.insert(
        "positive".to_owned(),
        tau_config::settings::CompactionPolicy {
            threshold: path_tau_config_settings::CompactionPolicyThreshold::Tokens(100),
            enable: true,
            when: path_tau_config_settings::ContextPolicyWhen {
                idle: None,
                at: path_tau_config_settings::ContextPolicyPoint::BeforeInference,
                statuses: None,
            },
        },
    );
    cid
}

fn fail_summary(h: &mut Harness, index: usize) {
    let compact = read_nth_prompt_created(h, index);
    assert_eq!(
        compact.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    let mut error = context_overflow_response(&compact);
    error.failure_kind = Some(tau_proto::ProviderFailureKind::RequestRejected);
    error.error_category = Some(tau_proto::ProviderErrorCategory::PromptFlagged);
    h.handle_provider_response_finished(error)
        .expect("terminal failure");
}

#[test]
fn paused_compaction_keeps_wake_without_retriggering() {
    for flush in [false, true] {
        check_covered_wake(flush);
    }
}

fn check_covered_wake(flush: bool) {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let cid = before_inference_policy(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid).to_string();
    h.publish_agent_delivery_with_advice(
        &cid,
        agent_id.clone(),
        "first".into(),
        tau_proto::AgentMessageKind::Message,
        None,
    )
    .expect("first message");
    h.try_advance_queue();
    fail_summary(&mut h, 1);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .len(),
        1
    );
    assert!(!h.has_ready_message_wake_on_selected_branch(&cid));
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(td.path(), "s1");
    let mut h =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let cid = h
        .runtime_agent_id_for_target_agent(Some(&agent_id))
        .expect("loaded");
    add_second_model(&mut h);
    select_asset_model(&mut h, "test/second");
    assert!(!h.has_ready_message_wake_on_selected_branch(&cid));
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .len(),
        1
    );
    if flush {
        h.flush_pending_input(&cid);
    } else {
        h.publish_agent_delivery_with_advice(
            &cid,
            agent_id,
            "fresh".into(),
            tau_proto::AgentMessageKind::Message,
            None,
        )
        .expect("new message");
        h.try_advance_queue();
    }
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        1
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

pub(super) fn append_passive_suffix(h: &mut Harness, agent_id: &tau_proto::AgentId) {
    connect_ready_configured_extension(h, "output-ext", "output-ext", tau_proto::ClientKind::Tool);
    h.handle_extension_event_inner(
        &crate::test_connection_id("output-ext"),
        Event::ExtPassiveContextAppendRequest(tau_proto::ExtPassiveContextAppendRequest {
            kind: tau_proto::PassiveContextKind::ExtensionOutput,
            inference_activation: false,
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: agent_id.clone(),
            operation_id: "suffix-1".to_owned(),
            body: "passive suffix".to_owned(),
        }),
    )
    .expect("passive suffix");
}

#[test]
fn paused_compaction_ui_follows_closed_suffix() {
    for reactive in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("start");
        let cid = before_inference_policy(&mut h);
        if reactive {
            h.config
                .available_roles
                .get_mut(&h.config.selected_role)
                .expect("role")
                .compactions
                .clear();
        }
        let id = durable_agent_id_for_conversation(&h, &cid);
        h.submit_user_prompt(test_session_id("s1"), "queued".to_owned())
            .expect("submit");
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(&id),
        );
        append_passive_suffix(&mut h, &id);
        if reactive {
            let ordinary = read_nth_prompt_created(&h, 1);
            h.handle_provider_response_finished(context_overflow_response(&ordinary))
                .expect("overflow");
        }
        let head = h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .head
            .expect("suffix");
        fail_summary(&mut h, 1 + usize::from(reactive));
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("records");
        let starts = records
            .iter()
            .filter_map(|r| match &r.event {
                Event::AgentStandaloneCompactionStarted(start) => Some(start),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(starts.len(), 2, "reactive={reactive}");
        assert_eq!(
            starts[1].supersedes.as_ref(),
            Some(&starts[0].transaction_id)
        );
        assert_eq!(starts[1].cut, starts[0].cut);
        assert_eq!(
            starts[1].resume_through,
            Some(tau_proto::AgentHead::Node(head))
        );
        let index = records.iter().position(|record|
            matches!(&record.event, Event::AgentStandaloneCompactionStarted(start) if start == starts[1])
        ).expect("successor");
        let before =
            tau_core::AgentTree::try_from_events(id.clone(), &records[..index]).expect("prefix");
        let mut invalid = starts[1].clone();
        invalid.resume_through = Some(tau_proto::AgentHead::Root);
        assert!(
            before
                .validate_event(&Event::AgentStandaloneCompactionStarted(invalid))
                .is_err()
        );
        if !reactive {
            let mut advanced = starts[1].clone();
            advanced.cut = tau_proto::AgentHead::Node(head);
            assert_ne!(advanced.cut, starts[0].cut);
            assert!(
                before
                    .validate_event(&Event::AgentStandaloneCompactionStarted(advanced))
                    .is_err()
            );
        }
        assert!(
            before
                .validate_event_at(tau_core::AgentEventParent::Root, &records[index].event)
                .is_err()
        );
        if reactive {
            // Accept the UI request one prompt generation earlier, before
            // materialization. Only the later claim should now be stale.
            let mut stale = records[..index].to_vec();
            let accepted = stale
                .iter()
                .position(|r| matches!(r.event, Event::AgentManualCompactionRequested(_)))
                .expect("request");
            let materialized = stale[..accepted]
                .iter()
                .rposition(|r| matches!(r.event, Event::AgentPromptStarted(_)))
                .expect("materialization");
            let mut events = stale[materialized..=accepted]
                .iter()
                .map(|r| r.event.clone())
                .collect::<Vec<_>>();
            events.rotate_right(1);
            if let Event::AgentManualCompactionRequested(request) = &mut events[0] {
                request.target_generation =
                    tau_proto::MaterializedPromptGeneration::from_inference_generation(1);
            }
            for (record, event) in stale[materialized..=accepted].iter_mut().zip(events) {
                record.event = event;
            }
            let tree = tau_core::AgentTree::try_from_events(id.clone(), &stale)
                .expect("earlier acceptance");
            assert!(tree.validate_event(&records[index].event).is_err());
        }
        tau_core::AgentTree::try_from_events(id, &records).expect("replay");
        h.shutdown().expect("shutdown");
    }
}

fn add_second_model(h: &mut Harness) {
    let model: tau_proto::ModelId = "test/model".into();
    let owner = h.provider_runtime.model_routes[&model].clone();
    let mut alternate = h.provider_runtime.model_info[&model].clone();
    alternate.id = "test/second".into();
    h.provider_runtime
        .available_models
        .push(alternate.id.clone());
    h.provider_runtime
        .model_routes
        .insert(alternate.id.clone(), owner);
    h.provider_runtime
        .model_info
        .insert(alternate.id.clone(), alternate);
}

#[test]
fn paused_compaction_model_switch_only_releases_new_input() {
    for cold in [false, true] {
        for fresh in [false, true] {
            let td = TempDir::new().expect("tempdir");
            let mut h = quiet_provider_harness(td.path()).expect("start");
            let cid = before_inference_policy(&mut h);
            let id = durable_agent_id_for_conversation(&h, &cid);
            h.submit_user_prompt(test_session_id("s1"), "first".to_owned())
                .expect("submit");
            fail_summary(&mut h, 1);
            if cold {
                h.shutdown().expect("shutdown");
                drop(h);
                wait_for_session_unlock(td.path(), "s1");
                h = quiet_provider_harness_with_start_reason(
                    td.path(),
                    tau_proto::SessionStartReason::Resume,
                )
                .expect("resume");
            }
            let cid = h
                .runtime_agent_id_for_target_agent(Some(id.as_str()))
                .expect("loaded");
            add_second_model(&mut h);
            if fresh {
                h.submit_user_prompt(test_session_id("s1"), "second".to_owned())
                    .expect("submit");
            }
            select_asset_model(&mut h, "test/second");
            assert!(!projects_pause(&h, &id));
            assert!(
                h.inference_compaction_failure(&cid, None).is_none(),
                "cold={cold} fresh={fresh}"
            );
            let records = h
                .session_runtime
                .agent_store
                .snapshot_agent_events_for_test(id.as_str())
                .expect("records");
            let ordinary = records
                .iter()
                .filter(|record| {
                    matches!(&record.event, Event::AgentInferenceDispatchStarted(start)
                    if start.operation == tau_proto::PromptOperation::Inference)
                })
                .count();
            assert_eq!(
                ordinary,
                1 + usize::from(fresh),
                "cold={cold} fresh={fresh}"
            );
            if fresh {
                let prompt = read_nth_prompt_created(&h, if cold { 0 } else { 2 });
                h.handle_provider_response_finished(provider_text_response(
                    &prompt.agent_prompt_id,
                    prompt.agent_id,
                    "done",
                ))
                .expect("complete");
            }
            select_asset_model(&mut h, "test/model");
            assert!(projects_pause(&h, &id));
            assert!(h.dispatch_blocked_for(&cid));
            h.shutdown().expect("shutdown");
        }
    }
}

fn projects_pause(h: &Harness, id: &tau_proto::AgentId) -> bool {
    h.agent_runtime
        .agent_watch
        .provider_status
        .get(id.as_str())
        .is_some_and(|status| {
            matches!(
                status.state,
                tau_proto::AgentWatchProviderState::Blocked {
                    category: tau_proto::AgentWatchProviderCategory::Compaction
                }
            )
        })
}

#[test]
fn paused_compaction_follows_pinned_role_not_default() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    let cid = before_inference_policy(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let role = h.config.selected_role.clone();
    h.submit_user_prompt(test_session_id("s1"), "first".to_owned())
        .expect("submit");
    fail_summary(&mut h, 1);
    add_second_model(&mut h);
    let mut other = h.config.available_roles[&role].clone();
    other.model = Some("test/second".into());
    h.config.available_roles.insert("other".to_owned(), other);
    let client = crate::harness::harness_connection_id();
    h.handle_ui_role_select(
        client,
        tau_proto::UiRoleSelect {
            role: "other".to_owned(),
        },
    )
    .expect("default");
    assert!(projects_pause(&h, &id));
    h.submit_user_prompt(test_session_id("s1"), "second".to_owned())
        .expect("submit");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        2
    );
    h.handle_ui_role_update(
        client,
        tau_proto::UiRoleUpdate {
            role,
            action: tau_proto::UiRoleUpdateAction::SetModel {
                model: Some("test/second".into()),
            },
        },
    )
    .expect("pin");
    assert!(!projects_pause(&h, &id));
    assert_eq!(
        read_nth_prompt_created(&h, 2).operation,
        tau_proto::PromptOperation::Inference
    );
    h.shutdown().expect("shutdown");
}

/// Cancellation suppresses summary delivery, not the committed activation
/// transfer.
#[test]
fn paused_compaction_cancelled_start_still_takes_over_trigger() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    h.submit_user_prompt(test_session_id("s1"), "ordinary".to_owned())
        .expect("submit");
    let inference = read_nth_prompt_created(&h, 0);
    h.publish_agent_delivery_with_advice(
        &cid,
        id.to_string(),
        "during inference".into(),
        tau_proto::AgentMessageKind::Message,
        None,
    )
    .expect("wake");
    let _tool = connect_test_tool(&mut h, "hold-start");
    h.handle_extension_event(
        "hold-start",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_STANDALONE_COMPACTION_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register");
    h.handle_provider_response_finished(context_overflow_response(&inference))
        .expect("park start");
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(id.clone()),
            agent_prompt_id: Some(inference.agent_prompt_id),
        },
    );
    h.handle_extension_event(
        "hold-start",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
    assert_eq!(
        event_log_count(
            &h,
            |event| matches!(event,Event::AgentStandaloneCompactionFailed(failed) if failed.reason == tau_proto::StandaloneCompactionFailureReason::Cancelled)
        ),
        1
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .len(),
        1
    );
    assert!(!h.has_ready_message_wake_on_selected_branch(&cid));
    h.shutdown().expect("shutdown");
    drop(h);
    wait_for_session_unlock(td.path(), "s1");
    let mut h =
        quiet_provider_harness_with_start_reason(td.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let cid = h
        .runtime_agent_id_for_target_agent(Some(id.as_str()))
        .expect("loaded");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .len(),
        1
    );
    assert!(!h.has_ready_message_wake_on_selected_branch(&cid));
    h.shutdown().expect("shutdown");
}
