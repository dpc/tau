//! Focused durable standalone backend-attempt accounting oracles.

#[path = "standalone_accounting/restore.rs"]
mod restore;

use std::collections::BTreeSet;

use tau_config::settings::AgentWatchRetryNotificationPolicy;

use super::*;

fn report_standalone_retry(h: &mut Harness, prompt: &tau_proto::AgentPromptCreated, attempt: u32) {
    let provider = h
        .provider_runtime
        .pending_prompts
        .get(&prompt.agent_prompt_id)
        .cloned()
        .expect("provider owner");
    h.handle_extension_event(
        provider.as_str(),
        TestProtocolItem::Event(Event::ProviderResponseUpdatedReported(
            ProviderResponseUpdated {
                agent_prompt_id: prompt.agent_prompt_id.clone(),
                agent_id: prompt.agent_id.clone(),
                deltas: Vec::new(),
                compaction: None,
                status: Some(tau_proto::ProviderResponseStatusUpdate {
                    text: "retrying".to_owned(),
                    clear_response: true,
                    retry: Some(tau_proto::ProviderRetryStatus {
                        category: tau_proto::ProviderRetryCategory::Transport,
                        attempt,
                        next_retry_delay_secs: 1,
                    }),
                    native_tool: None,
                }),
                response_stats: None,
                originator: prompt.originator.clone(),
            },
        )),
    )
    .expect("record retry");
}

/// A failed standalone provider terminal must replace its retry snapshot for
/// current and warm late watchers, while restart reconstructs the durable pause
/// for cold late watchers.
#[test]
fn standalone_failure_terminalizes_warm_provider_watch_status() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let watched_id = {
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        let info = h
            .provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model");
        info.supports_compaction = false;
        info.supports_standalone_compaction = true;
        h.config
            .accepted_harness_settings
            .agent_watch_retry_notification_threshold =
            AgentWatchRetryNotificationPolicy::from_raw(0);
        let watched_cid = ensure_test_user_agent(&mut h);
        let watched_id = durable_agent_id_for_conversation(&h, &watched_cid).to_string();
        let watcher_cid = h.create_durable_user_agent(
            h.session_runtime.current_session_id.clone(),
            &h.config.selected_role.clone(),
        );
        let late_cid = h.create_durable_user_agent(
            h.session_runtime.current_session_id.clone(),
            &h.config.selected_role.clone(),
        );
        let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid).to_string();
        let late_id = durable_agent_id_for_conversation(&h, &late_cid).to_string();
        h.set_agent_watch(
            &watcher_id,
            &watched_id,
            true,
            tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        );

        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(&watched_id),
        );
        let prompt = read_nth_prompt_created(&h, 0);
        report_standalone_retry(&mut h, &prompt, 1);
        assert!(matches!(
            h.agent_runtime.agent_watch.provider_status[&watched_id].state,
            tau_proto::AgentWatchProviderState::Retrying { attempt: 1, .. }
        ));

        h.handle_provider_response_finished(ProviderResponseFinished {
            dispatch_to_first_semantic_us: None,
            compaction_input_bytes: None,
            error_category: None,
            automatic_compaction_decision: None,
            output_length_disposition: tau_proto::OutputLengthDisposition::None,
            estimated_api_cost_rates: None,
            estimated_api_cost_increment: None,
            agent_prompt_id: prompt.agent_prompt_id.clone(),
            agent_id: prompt.agent_id,
            output_items: Vec::new(),
            stop_reason: tau_proto::ProviderStopReason::Error,
            error: Some("private provider failure".to_owned()),
            failure_kind: None,
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
            originator: prompt.originator,
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        })
        .expect("record terminal failure");
        assert!(matches!(
            h.agent_runtime.agent_watch.provider_status[&watched_id].state,
            tau_proto::AgentWatchProviderState::Blocked {
                category: tau_proto::AgentWatchProviderCategory::Compaction,
            }
        ));
        let watcher_statuses = session_agent_message_received_events(&h)
            .into_iter()
            .filter(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchProviderStatus
                    && message.recipient_id.as_str() == watcher_id
            })
            .collect::<Vec<_>>();
        assert_eq!(watcher_statuses.len(), 3);
        assert!(matches!(
            watcher_statuses[2]
                .watch_provider_status
                .as_ref()
                .expect("terminal status")
                .state,
            tau_proto::AgentWatchProviderState::Blocked {
                category: tau_proto::AgentWatchProviderCategory::Compaction,
            }
        ));

        h.set_agent_watch(
            &late_id,
            &watched_id,
            true,
            tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
        );
        let late_status = session_agent_message_received_events(&h)
            .into_iter()
            .rev()
            .find(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchProviderStatus
                    && message.recipient_id.as_str() == late_id
            })
            .expect("warm late-watch snapshot");
        let late_status = late_status
            .watch_provider_status
            .expect("typed warm late-watch status");
        assert!(late_status.initial);
        assert!(matches!(
            late_status.state,
            tau_proto::AgentWatchProviderState::Blocked {
                category: tau_proto::AgentWatchProviderCategory::Compaction,
            }
        ));
        h.shutdown().expect("shutdown");
        watched_id
    };

    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert!(
        resumed
            .agent_runtime
            .agent_watch
            .provider_status
            .contains_key(&watched_id),
        "durable failure reconstructs the pause after restart"
    );
    let cold_late_cid = resumed.create_durable_user_agent(
        resumed.session_runtime.current_session_id.clone(),
        &resumed.config.selected_role.clone(),
    );
    let cold_late_id = durable_agent_id_for_conversation(&resumed, &cold_late_cid).to_string();
    let provider_status_count = |h: &Harness| {
        session_agent_message_received_events(h)
            .into_iter()
            .filter(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchProviderStatus
                    && message.recipient_id.as_str() == cold_late_id
            })
            .count()
    };
    let before = provider_status_count(&resumed);
    resumed.set_agent_watch(
        &cold_late_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    assert_eq!(
        provider_status_count(&resumed),
        before + 1,
        "cold late watch receives the reconstructed pause"
    );
}

/// User cancellation must retire the exact standalone retry snapshot without
/// projecting cancellation as a provider terminal error to current or late
/// watchers.
#[test]
fn standalone_cancellation_retires_warm_provider_watch_status() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    h.config
        .accepted_harness_settings
        .agent_watch_retry_notification_threshold = AgentWatchRetryNotificationPolicy::from_raw(0);
    let watched_cid = ensure_test_user_agent(&mut h);
    let watched_id = durable_agent_id_for_conversation(&h, &watched_cid).to_string();
    let watcher_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let late_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let watcher_id = durable_agent_id_for_conversation(&h, &watcher_cid).to_string();
    let late_id = durable_agent_id_for_conversation(&h, &late_cid).to_string();
    h.set_agent_watch(
        &watcher_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(&watched_id),
    );
    let prompt = read_nth_prompt_created(&h, 0);
    for attempt in 1..=70 {
        report_standalone_retry(&mut h, &prompt, attempt);
    }
    let watcher_provider_status_count = |h: &Harness| {
        session_agent_message_received_events(h)
            .into_iter()
            .filter(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchProviderStatus
                    && message.recipient_id.as_str() == watcher_id
            })
            .count()
    };
    let retry_notifications = watcher_provider_status_count(&h);
    assert!(retry_notifications > 0);

    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(crate::parse_agent_id(&watched_id)),
            agent_prompt_id: Some(prompt.agent_prompt_id.clone()),
        },
    );
    for attempt in [70, 71, u32::MAX] {
        report_standalone_retry(&mut h, &prompt, attempt);
    }
    assert_eq!(
        h.prompt_coordination
            .standalone_accounting
            .awaiting_corrections[&prompt.agent_prompt_id]
            .get(),
        71
    );

    assert!(
        h.agent_runtime
            .agent_watch
            .provider_status
            .contains_key(&watched_id),
        "cancelled standalone prompt is paused instead of retrying"
    );
    assert_eq!(
        watcher_provider_status_count(&h),
        retry_notifications + 1,
        "cancellation publishes one blocked transition"
    );
    h.set_agent_watch(
        &late_id,
        &watched_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    assert!(
        session_agent_message_received_events(&h)
            .into_iter()
            .any(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchProviderStatus
                    && message.recipient_id.as_str() == late_id
            }),
        "warm late watcher receives the pause, not the retired retry snapshot"
    );
}

/// Standalone accounting accepts consecutive reports only, never fills gaps,
/// and installs validated output as one replacement boundary.
#[test]
fn manual_standalone_compact_installs_one_boundary() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    info.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(900));
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("durable agent");

    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(&agent_id),
    );
    let prompt = read_nth_prompt_created(&h, 0);
    assert_eq!(
        prompt.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    let events = event_log_events(&h);
    let (started_index, started) = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some((index, started.clone())),
            _ => None,
        })
        .expect("durable start");
    let prompt_index = events
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::AgentPromptCreated(created)
                    if created.agent_prompt_id == prompt.agent_prompt_id
            )
        })
        .expect("provider prompt");
    assert!(
        started_index < prompt_index,
        "durable start must commit before provider dispatch"
    );
    assert_eq!(started.compact_prompt_id, prompt.agent_prompt_id);
    assert_eq!(started.model, prompt.model);
    assert_eq!(started.operation, prompt.operation);
    let provider = h
        .provider_runtime
        .pending_prompts
        .get(&prompt.agent_prompt_id)
        .cloned()
        .expect("provider owner");
    for attempt in [0, 1, 1, 64, u32::MAX, 2, 1, 0] {
        let text = if attempt == u32::MAX {
            "retry-overbound"
        } else {
            "retrying"
        };
        h.handle_extension_event(
            provider.as_str(),
            TestProtocolItem::Event(Event::ProviderResponseUpdatedReported(
                ProviderResponseUpdated {
                    agent_prompt_id: prompt.agent_prompt_id.clone(),
                    agent_id: prompt.agent_id.clone(),
                    deltas: Vec::new(),
                    compaction: None,
                    status: Some(tau_proto::ProviderResponseStatusUpdate {
                        text: text.to_owned(),
                        clear_response: true,
                        retry: Some(tau_proto::ProviderRetryStatus {
                            category: tau_proto::ProviderRetryCategory::Transport,
                            attempt,
                            next_retry_delay_secs: 1,
                        }),
                        native_tool: None,
                    }),
                    response_stats: None,
                    originator: prompt.originator.clone(),
                },
            )),
        )
        .expect("ingest duplicate or jumped retry terminal");
    }
    assert_eq!(
        h.prompt_coordination
            .standalone_accounting
            .highest_retry_attempt
            .get(&prompt.agent_prompt_id),
        Some(&2),
        "out-of-contract retry status must not become accounting authority"
    );
    assert!(
        h.prompt_coordination
            .standalone_accounting
            .rejected_retry_bounds
            .contains(&prompt.agent_prompt_id),
        "the first out-of-contract status records one bounded diagnostic"
    );
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::ProviderResponseUpdated(updated)
            if updated.status.as_ref().is_some_and(|status|
                status.text == "retry-overbound" && status.retry.is_none())
    )));
    assert!(
        h.agent_runtime
            .agent_watch
            .provider_status
            .values()
            .any(|status| {
                status.agent_prompt_id == prompt.agent_prompt_id
                    && matches!(
                        status.state,
                        tau_proto::AgentWatchProviderState::Retrying { attempt: 2, .. }
                    )
            })
    );
    let response = ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: prompt.agent_prompt_id,
        agent_id: crate::parse_agent_id(&agent_id),
        output_items: vec![ContextItem::Message(tau_proto::MessageItem {
            provider_content: Vec::new(),
            role: tau_proto::ContextRole::Assistant,
            content: vec![tau_proto::ContentPart::Text {
                text: "summary".to_owned(),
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
        originator: tau_proto::PromptOriginator::User,
        usage: Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 226_200,
            response_received_tokens: 4_500,
            ..Default::default()
        }),
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    };
    h.handle_provider_response_finished(response.clone())
        .expect("accept compact response");
    h.handle_provider_response_finished(response)
        .expect("ignore duplicate compact response");
    assert!(
        !h.agent_runtime
            .agent_watch
            .provider_status
            .contains_key(agent_id.as_str()),
        "successful standalone terminal must retire the retry snapshot"
    );

    let compacted: Vec<_> = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentCompacted(compacted) => Some(compacted),
            _ => None,
        })
        .collect();
    assert_eq!(compacted.len(), 1);
    let accounting = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ProviderStandaloneExecutionAccounted(accounted) => Some(accounted),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(accounting.len(), 3);
    for attempt in 1..=2 {
        assert!(accounting.iter().any(|accounted| {
            accounted.logical_attempt.get() == attempt
                && accounted.usage == tau_proto::StandaloneExecutionUsage::Unknown
                && accounted.output == tau_proto::StandaloneExecutionOutput::Rejected
        }));
    }
    let accounting = accounting
        .iter()
        .find(|accounted| accounted.logical_attempt.get() == 3)
        .expect("terminal attempt accounting");
    assert_eq!(accounting.session_id, test_session_id("s1"));
    assert_eq!(accounting.transaction_id, started.transaction_id);
    assert_eq!(
        accounting.output,
        tau_proto::StandaloneExecutionOutput::Accepted
    );
    assert!(matches!(
        &accounting.usage,
        tau_proto::StandaloneExecutionUsage::Known(usage)
            if usage.prompt_sent_tokens == 226_200
                && usage.response_received_tokens == 4_500
    ));
    assert_eq!(
        (
            compacted[0].original_input_tokens,
            compacted[0].compaction_output_tokens,
        ),
        (
            Some(tau_proto::TokenCount::new(226_200)),
            Some(tau_proto::TokenCount::new(4_500)),
        ),
        "the durable boundary must retain canonical provider usage"
    );
    assert_eq!(
        (
            &compacted[0].compact_prompt_id,
            &compacted[0].model,
            compacted[0].operation,
        ),
        (
            &started.compact_prompt_id,
            &started.model,
            started.operation,
        ),
        "terminal correlation must be copied from the durable start"
    );
    assert!(matches!(
        agent_tree_for_conversation(&h, &cid).current_branch().last(),
        Some(tau_core::AgentEntry::Compaction {
            replacement_window, ..
        })
            if replacement_window.len() == 1
    ));
    assert!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(&agent_id)
            .expect("durable events")
            .iter()
            .any(|record| matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.estimated_api_cost_increment.is_some()
            )),
        "canonical standalone accounting must be durable"
    );
    let live_usage = h.session_runtime.current_session_state.token_usage.clone();
    h.shutdown().expect("shutdown");
    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let resumed_cid = ensure_test_user_agent(&mut resumed);
    let _ = resumed_cid;
    assert_eq!(
        resumed.session_runtime.current_session_state.token_usage, live_usage,
        "cold replay must rebuild the same standalone accounting ledger"
    );
    resumed.shutdown().expect("shutdown resumed harness");
}

/// Real production scheduler reports beyond the former 64-attempt ceiling must
/// yield exactly one fact per evidenced attempt and identical cold ledgers.
#[test]
fn production_scheduler_seventy_retries_account_and_replay_once() {
    use super::super::provider_retry::{make_retry_due, report_admission};

    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("start");
    let frames = connect_ready_configured_extension(
        &mut h,
        "retry-provider",
        "retry-provider",
        tau_proto::ClientKind::Provider,
    );
    let provider = crate::test_connection_id("retry-provider");
    h.extensions
        .entries
        .get_mut(&provider)
        .expect("provider")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    h.provider_runtime
        .model_routes
        .insert("test/model".into(), provider.clone());
    let admit = |h: &mut Harness| {
        let request = frames
            .lock()
            .expect("frames")
            .iter()
            .rev()
            .find_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::AgentProviderAttemptPrepareRequested(request)) => Some(request.clone()),
                _ => None,
            })
            .expect("fresh content-free preparation");
        h.handle_extension_event_inner(
            &provider,
            Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
                provider: request.model.provider.clone(),
                profile_epoch: 1,
            }),
        )
        .expect("profile epoch");
        report_admission(
            h,
            &provider,
            &request,
            1,
            tau_proto::ProviderAttemptAdmissionStage::Prepared,
        );
        report_admission(
            h,
            &provider,
            &request,
            1,
            tau_proto::ProviderAttemptAdmissionStage::Ready,
        );
        request
    };
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let initial = admit(&mut h);
    let mut prompt = read_nth_prompt_created(&h, 0);
    let original = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .activation_dispatch
        .clone();
    let (transaction, cut, compact_prompt) = match original {
        ActivationDispatchState::Running {
            id,
            cut,
            compact_prompt_id,
            ..
        } => (id, cut, compact_prompt_id),
        _ => panic!("running compaction"),
    };
    let mut attempts = BTreeSet::from([prompt.agent_prompt_id.clone()]);
    for failure in 1..=70 {
        h.handle_extension_event_inner(
            &provider,
            Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
                incomplete_thinking: false,
                dispatch_to_first_semantic_us: None,
                agent_prompt_id: prompt.agent_prompt_id.clone(),
                agent_id: prompt.agent_id.clone(),
                category: tau_proto::ProviderRetryCategory::Transport,
                retry_after_millis: None,
                error: None,
                usage: None,
                backend: None,
                provider_response_id: None,
                ws_pool_delta: None,
            }),
        )
        .expect("authenticated finite failure");
        assert!(matches!(
            h.agent_runtime.agent_watch.provider_status[agent_id.as_str()].state,
            tau_proto::AgentWatchProviderState::Retrying { attempt, .. } if attempt == failure
        ));
        let reserved = h.prompt_coordination.provider_admission.retries[&cid]
            .failed
            .retry
            .successor_agent_prompt_id
            .clone();
        make_retry_due(&mut h, &cid);
        let preparation = admit(&mut h);
        assert_eq!(preparation.episode_id, initial.episode_id);
        assert_eq!(preparation.attempt.get(), failure + 1);
        assert_eq!(preparation.agent_prompt_id, reserved);
        prompt = read_nth_prompt_created(&h, failure as usize);
        assert_eq!(prompt.agent_prompt_id, reserved);
        assert!(attempts.insert(prompt.agent_prompt_id.clone()));
        assert!(matches!(
            &h.agent_runtime.agent_registry.agents[&cid].dispatch.activation_dispatch,
            ActivationDispatchState::Running { id, cut: current_cut, compact_prompt_id, active_attempt_id, .. }
            if id == &transaction && current_cut == &cut && compact_prompt_id == &compact_prompt
                && active_attempt_id == &prompt.agent_prompt_id
        ));
    }
    assert_eq!(attempts.len(), 71);
    let mut terminal = strict_fake_compact_response(&prompt).expect("valid summary");
    terminal.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 1_000,
        response_received_tokens: 100,
        ..Default::default()
    });
    // A provider terminal counter cannot independently grant accounting
    // authority.
    terminal.provider_attempt = tau_proto::ProviderAttempt::new(u32::MAX).expect("finite claim");
    h.handle_extension_event_inner(
        &provider,
        Event::ProviderResponseFinishedReported(terminal.into()),
    )
    .expect("authenticated final outcome");
    let events = event_log_events(&h);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::ProviderAttemptFailed(_)))
            .count(),
        70
    );
    let facts = events
        .iter()
        .filter_map(|event| match event {
            Event::ProviderStandaloneExecutionAccounted(fact) => Some(fact.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(facts.len(), 71);
    for (index, fact) in facts.iter().enumerate() {
        assert_eq!(fact.logical_attempt.get() as usize, index + 1);
        if index < 70 {
            assert_eq!(fact.usage, tau_proto::StandaloneExecutionUsage::Unknown);
            assert_eq!(fact.estimated_api_cost_increment, None);
            assert_eq!(fact.output, tau_proto::StandaloneExecutionOutput::Rejected);
        }
    }
    assert!(
        matches!(&facts[70].usage, tau_proto::StandaloneExecutionUsage::Known(usage)
        if usage.prompt_sent_tokens == 1_000 && usage.response_received_tokens == 100)
    );
    assert_eq!(
        facts[70].output,
        tau_proto::StandaloneExecutionOutput::Accepted
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::AgentCompacted(_)))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::AgentStandaloneCompactionFailed(_)))
    );
    assert!(
        h.prompt_coordination
            .standalone_accounting
            .retained
            .is_empty()
    );
    let live_usage = h.session_runtime.current_session_state.token_usage.clone();
    assert_eq!(live_usage.total.requests, 71);
    let live_cost = h
        .agent_runtime
        .agent_registry
        .cost_ledger
        .self_cost(&agent_id);
    h.shutdown().expect("shutdown");
    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("cold resume");
    ensure_test_user_agent(&mut resumed);
    assert_eq!(
        resumed.session_runtime.current_session_state.token_usage,
        live_usage
    );
    assert_eq!(
        resumed
            .agent_runtime
            .agent_registry
            .cost_ledger
            .self_cost(&agent_id),
        live_cost
    );
    let replayed = resumed
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("cold facts")
        .into_iter()
        .filter_map(|record| match record.event {
            Event::ProviderStandaloneExecutionAccounted(fact) => Some(fact),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(replayed, facts);
    assert!(
        !event_log_events(&resumed)
            .iter()
            .any(|event| matches!(event, Event::AgentPromptCreated(_)))
    );
    resumed.shutdown().expect("shutdown resumed harness");
}

/// A recovered semantic-persistence capacity wake must republish one retained
/// manual start with its original identity and dispatch provider work once.
#[test]
fn manual_compact_capacity_recovery_retries_retained_start_once() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let model = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    model.supports_compaction = false;
    model.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let target_agent_id = durable_agent_id_for_conversation(&h, &cid);
    connect_test_tool(&mut h, "manual-start-interceptor");
    h.handle_extension_event(
        "manual-start-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_STANDALONE_COMPACTION_STARTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register manual start interceptor");

    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(target_agent_id.as_str()),
    );
    let retained = h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .map(|pending| pending.event.clone())
        .expect("manual start parked before semantic admission");
    let Event::AgentStandaloneCompactionStarted(retained) = retained else {
        panic!("intercepted UI owner must be the exact standalone start");
    };
    reject_next_semantic_admission(&h);
    h.handle_extension_event(
        "manual-start-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release manual start into semantic admission Full");
    h.handle_disconnect(&crate::test_connection_id("manual-start-interceptor"));
    assert!(
        h.prompt_coordination
            .compaction_runtime
            .rejected_ui_boundary_facts
            .contains_key(&cid),
        "manual start retained after semantic admission Full"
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
        0,
        "provider work cannot dispatch before the start commits"
    );

    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("persistence owner")
        .signal_capacity_ready_for_test();
    let mut served_clients = 0;
    h.handle_runtime_event(
        HarnessEvent::Command(HarnessCommand::SemanticPersistenceProgress),
        &mut served_clients,
    )
    .expect("capacity recovery retries retained manual start");
    assert!(
        h.prompt_coordination
            .compaction_runtime
            .rejected_ui_boundary_facts
            .is_empty(),
        "the capacity wake consumes the retained manual start"
    );
    assert_eq!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(target_agent_id.as_str())
            .expect("durable agent events")
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentStandaloneCompactionStarted(started)
                    if started.transaction_id == retained.transaction_id
                        && started.compact_prompt_id == retained.compact_prompt_id
            ))
            .count(),
        1,
        "the semantic progress wake commits the exact retained start"
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentPromptCreated(prompt)
                    if prompt.agent_prompt_id == retained.compact_prompt_id
            ))
            .count(),
        1,
        "the semantic progress wake dispatches provider work once"
    );

    h.handle_publication_capacity_ready();
    assert_eq!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(target_agent_id.as_str())
            .expect("durable agent events")
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentStandaloneCompactionStarted(started)
                    if started.transaction_id == retained.transaction_id
                        && started.compact_prompt_id == retained.compact_prompt_id
            ))
            .count(),
        1,
        "the exact retained start commits once across duplicate wakes"
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentPromptCreated(prompt)
                    if prompt.agent_prompt_id == retained.compact_prompt_id
            ))
            .count(),
        1,
        "a duplicate capacity wake does not dispatch provider work again"
    );
    h.shutdown().expect("shutdown");
}

/// Accounting and compaction outcomes retain independent exact publications
/// when both semantic admissions reject, then each commits once after recovery.
#[test]
fn standalone_accounting_and_outcome_append_rejections_recover_independently() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);

    reject_semantic_admissions(&h, 2);
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid compact response"),
    )
    .expect("terminal processing retains rejected publications");

    assert_eq!(
        h.prompt_coordination.standalone_accounting.retained.len(),
        1,
        "accounting owns its own retained slot"
    );
    assert_eq!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .len(),
        1,
        "the independent outcome retains its existing agent slot"
    );

    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("persistence owner")
        .signal_capacity_ready_for_test();
    let mut served_clients = 0;
    h.handle_runtime_event(
        HarnessEvent::Command(HarnessCommand::SemanticPersistenceProgress),
        &mut served_clients,
    )
    .expect("capacity recovery retries retained accounting and outcome");
    assert!(
        h.prompt_coordination
            .standalone_accounting
            .retained
            .is_empty()
            && h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty(),
        "the semantic progress wake consumes both retained owners"
    );
    let recovered_events = event_log_events(&h);
    assert_eq!(
        recovered_events
            .iter()
            .filter(|event| matches!(
                event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            ))
            .count(),
        1
    );
    assert_eq!(
        recovered_events
            .iter()
            .filter(|event| matches!(event, Event::AgentCompacted(_)))
            .count(),
        1
    );
    h.handle_publication_capacity_ready();
    let events = event_log_events(&h);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            ))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::AgentCompacted(_)))
            .count(),
        1
    );
    let accounting_record = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events")
        .into_iter()
        .find(|record| {
            matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            )
        })
        .expect("durable accounting record");
    assert_eq!(
        accounting_record.source,
        Some(tau_core::PersistedEventSource::Connection(
            crate::harness::harness_connection_id().clone()
        )),
        "retained retry preserves canonical harness source"
    );
    assert!(
        h.prompt_coordination
            .standalone_accounting
            .retained
            .is_empty()
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

/// A real byte-extension Full must quiesce the runtime command queue until an
/// independent accepted worker frame retires; the provider terminal arrives
/// once.
#[test]
fn standalone_byte_pressure_quiesces_until_worker_capacity_returns() {
    assert_terminal_byte_pressure_recovers(true);
}

/// Ordinary gated completion must also quiesce under unchanged byte pressure
/// and finish its outer turn once when accepted worker bytes are released.
#[test]
fn ordinary_byte_pressure_quiesces_until_worker_capacity_returns() {
    assert_terminal_byte_pressure_recovers(false);
}

/// Exercises the shared staging rollback through each terminal owner.
fn assert_terminal_byte_pressure_recovers(standalone: bool) {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let blocker_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let blocker_id = durable_agent_id_for_conversation(&h, &blocker_cid);
    if standalone {
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(agent_id.as_str()),
        );
    } else {
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("ordinary terminal".to_owned()))
            .expect("dispatch");
    }
    let compact = read_nth_prompt_created(&h, 0);
    let owner = h
        .session_runtime
        .persistence_owner
        .as_ref()
        .expect("owner")
        .clone();
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    drain_actual_persistence_commands(&mut h);
    owner.pause_frame_writes_for_test(true);
    h.publish_for_agent(
        &blocker_cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: blocker_id,
            text: "b".repeat(1024 * 1024),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    // The held accepted frame leaves ample room for accounting and sizing,
    // but not for the replacement's complete validation/fold/frame charge.
    owner.limit_available_bytes_for_test(256 * 1024);
    h.handle_provider_response_finished(provider_text_response(
        &compact.agent_prompt_id,
        compact.agent_id.clone(),
        &"s".repeat(128 * 1024),
    ))
    .expect("one successful provider terminal");
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    let terminal_count = |h: &Harness| {
        event_log_events(h)
            .iter()
            .filter(|event| match event {
                Event::AgentCompacted(outcome) => {
                    outcome.compact_prompt_id == compact.agent_prompt_id
                }
                Event::ProviderResponseFinished(outcome) => {
                    outcome.agent_prompt_id == compact.agent_prompt_id
                }
                _ => false,
            })
            .count()
    };
    assert_eq!(terminal_count(&h), 0);
    assert!(
        drain_actual_persistence_commands(&mut h) > 0,
        "observe the real Full wake"
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    owner.pause_frame_writes_for_test(false);
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    assert!(
        drain_actual_persistence_commands(&mut h) > 0,
        "worker release wakes retained publication"
    );
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    assert_eq!(terminal_count(&h), 1);
    if standalone {
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(event,
                    Event::ProviderStandaloneExecutionAccounted(accounted)
                        if accounted.agent_prompt_id == compact.agent_prompt_id
                ))
                .count(),
            1
        );
    } else {
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(event, Event::AgentOuterTurnFinished(_)))
                .count(),
            1
        );
    }
    h.shutdown().expect("shutdown");
}

/// Consumes queued runtime notifications, bounding a self-generated recovery
/// chain without synthesizing a progress command or resending provider output.
pub(super) fn drain_actual_persistence_commands(h: &mut Harness) -> usize {
    let mut progress = 0;
    let mut served_clients = 0;
    for _ in 0..64 {
        let Ok(event) = h.runtime_io.rx.try_recv() else {
            return progress;
        };
        let event = h.expand_component_ingress_wake(event);
        if matches!(
            event,
            HarnessEvent::Command(HarnessCommand::SemanticPersistenceProgress)
        ) {
            progress += 1;
        }
        h.handle_runtime_event(event, &mut served_clients)
            .expect("runtime command");
    }
    panic!("runtime did not quiesce without independent capacity progress");
}

/// A committed cancellation retires a previously rejected success, while a
/// rejected cancellation keeps the last owed outcome and success-first wins.
#[test]
fn retained_standalone_success_is_retired_only_by_committed_outcome() {
    for (cancel_rejected, success_first) in [(false, false), (true, false), (false, true)] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        let info = h
            .provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model");
        info.supports_compaction = false;
        info.supports_standalone_compaction = true;
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        seed_reactive_compaction_prefix(&mut h, &cid);
        let initial_tree = agent_tree_for_conversation(&h, &cid).clone();
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(agent_id.as_str()),
        );
        let compact = read_nth_prompt_created(&h, 0);
        // Accounting succeeds; only the prepared replacement is rejected.
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("owner")
            .reject_admissions_after_for_test(1, 1);
        h.handle_provider_response_finished(
            strict_fake_compact_response(&compact).expect("valid response"),
        )
        .expect("retain successful terminal");
        let agent = &h.agent_runtime.agent_registry.agents[&cid];
        assert!(matches!(
            &agent.dispatch.activation_dispatch,
            ActivationDispatchState::Running { compact_prompt_id, .. }
                if compact_prompt_id == &compact.agent_prompt_id
        ));
        assert_eq!(
            agent.dispatch.in_flight_prompt.as_ref(),
            Some(&compact.agent_prompt_id)
        );
        assert_eq!(
            agent_tree_for_conversation(&h, &cid).current_branch(),
            initial_tree.current_branch()
        );
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(&cid)
        );
        if success_first {
            h.handle_publication_capacity_ready();
        } else if cancel_rejected {
            reject_next_semantic_admission(&h);
        }
        h.handle_cancel_prompt(
            crate::harness::harness_connection_id(),
            &tau_proto::UiCancelPrompt {
                session_id: test_session_id("s1"),
                target_agent_id: Some(agent_id.clone()),
                agent_prompt_id: Some(compact.agent_prompt_id.clone()),
            },
        );
        assert_eq!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(&cid),
            cancel_rejected,
            "only a rejected cancellation may retain an owed outcome"
        );
        assert_eq!(
            h.prompt_coordination
                .prompt_runtime
                .agents
                .contains_key(&compact.agent_prompt_id),
            cancel_rejected,
            "finished provider route retires with its canonical outcome"
        );
        if cancel_rejected {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: test_session_id("s1"),
                    target_agent_id: Some(agent_id.clone()),
                    agent_prompt_id: Some(compact.agent_prompt_id.clone()),
                },
            );
        }
        for _ in 0..3 {
            h.handle_publication_capacity_ready();
        }
        if !success_first {
            assert_eq!(
                agent_tree_for_conversation(&h, &cid).current_branch(),
                initial_tree.current_branch()
            );
            assert!(
                !h.agent_has_accepted_work(&cid, &agent_id),
                "canceled compaction must not block unload"
            );
        }
        assert!(
            h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .is_empty()
        );
        let events = event_log_events(&h);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::AgentCompacted(_)))
                .count(),
            usize::from(success_first)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event,
                    Event::AgentStandaloneCompactionFailed(failed)
                        if failed.reason == tau_proto::StandaloneCompactionFailureReason::Cancelled
                ))
                .count(),
            usize::from(!success_first)
        );
        h.shutdown().expect("shutdown");
        let mut resumed =
            quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
                .expect("resume");
        let resumed_cid = ensure_test_user_agent(&mut resumed);
        if !success_first {
            assert_eq!(
                agent_tree_for_conversation(&resumed, &resumed_cid).current_branch(),
                initial_tree.current_branch()
            );
        }
        let records = resumed
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("cold records");
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(&record.event, Event::AgentCompacted(_)))
                .count(),
            usize::from(success_first)
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(&record.event,
                    Event::AgentStandaloneCompactionFailed(failed)
                        if failed.reason == tau_proto::StandaloneCompactionFailureReason::Cancelled
                ))
                .count(),
            usize::from(!success_first)
        );
        resumed.shutdown().expect("shutdown resumed");
    }
}

/// After seventy retries, an append-rejected cancellation freezes attempt 71
/// before its late correction, without blocking cancellation or counting usage
/// correction as another request. Replay must preserve that accounting.
#[test]
fn rejected_cancellation_accounting_orders_late_terminal_correction() {
    assert_late_terminal_correction(false);
}

/// An oversized late observation must preserve known zero as a correction,
/// not a second request or an unknown usage record (including cold replay).
#[test]
fn oversized_cancelled_terminal_preserves_known_zero_correction() {
    assert_late_terminal_correction(true);
}

fn assert_late_terminal_correction(oversized: bool) {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    for attempt in 1..=70 {
        report_standalone_retry(&mut h, &compact, attempt);
    }
    reject_next_semantic_admission(&h);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id.clone()),
            agent_prompt_id: Some(compact.agent_prompt_id.clone()),
        },
    );
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::AgentStandaloneCompactionFailed(failed)
            if failed.reason == tau_proto::StandaloneCompactionFailureReason::Cancelled
    )));
    assert_eq!(
        h.prompt_coordination
            .standalone_accounting
            .awaiting_corrections[&compact.agent_prompt_id]
            .get(),
        71
    );
    let mut terminal = strict_fake_compact_response(&compact).expect("valid late terminal");
    let (sent, received) = if oversized { (0, 0) } else { (1_000, 100) };
    if oversized {
        terminal.backend = Some(tau_proto::ProviderBackend {
            kind: tau_proto::ProviderBackendKind::PublicResponses,
            transport: tau_proto::ProviderBackendTransport::HttpSse,
            stale_chain_fallback: false,
            base_url: "x".repeat(tau_proto::MAX_SEMANTIC_MESSAGE_BYTES as usize),
        });
    }
    terminal.provider_attempt = tau_proto::ProviderAttempt::new(u32::MAX).expect("provider claim");
    terminal.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: sent,
        response_received_tokens: received,
        ..Default::default()
    });
    h.handle_provider_response_finished(terminal.clone())
        .expect("queue correction behind rejected initial");
    h.handle_provider_response_finished(terminal)
        .expect("duplicate correction cannot add a request");
    assert_eq!(
        h.prompt_coordination.standalone_accounting.retained.len(),
        1
    );
    assert_eq!(
        h.prompt_coordination
            .standalone_accounting
            .pending_corrections
            .len(),
        1
    );

    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("persistence owner")
        .signal_capacity_ready_for_test();
    let mut served_clients = 0;
    h.handle_runtime_event(
        HarnessEvent::Command(HarnessCommand::SemanticPersistenceProgress),
        &mut served_clients,
    )
    .expect("capacity recovery retries accounting before its correction");
    let recovered_events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events after capacity recovery");
    assert_eq!(
        recovered_events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
                        && accounted.logical_attempt.get() == 71
            ))
            .count(),
        1
    );
    assert_eq!(
        recovered_events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected.agent_prompt_id == compact.agent_prompt_id
            ))
            .count(),
        1
    );
    h.handle_publication_capacity_ready();
    let events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events");
    let initial = events
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
                        && accounted.logical_attempt.get() == 71
            )
        })
        .expect("committed initial");
    let correction = events
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected.agent_prompt_id == compact.agent_prompt_id
            )
        })
        .expect("committed correction");
    assert!(initial < correction);
    assert!(matches!(&events[correction].event,
        Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
            if corrected.logical_attempt.get() == 71
                && (!oversized || corrected.backend.is_none())
                && corrected.model == compact.model
                && corrected.estimated_api_cost_rates.is_some()
                && corrected.estimated_api_cost_increment.is_some()
                && matches!(&corrected.usage, tau_proto::StandaloneExecutionUsage::Known(usage)
                    if usage.model.as_ref() == Some(&compact.model) && usage.prompt_sent_tokens == sent && usage.response_received_tokens == received)
    ));
    assert_eq!(
        events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            ))
            .count(),
        71
    );
    assert_eq!(
        events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected.agent_prompt_id == compact.agent_prompt_id
            ))
            .count(),
        1
    );
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        71
    );
    let live_usage = h.session_runtime.current_session_state.token_usage.clone();
    h.shutdown().expect("shutdown");
    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume after corrected cancellation");
    ensure_test_user_agent(&mut resumed);
    assert_eq!(
        resumed.session_runtime.current_session_state.token_usage,
        live_usage
    );
    assert!(
        !event_log_events(&resumed)
            .iter()
            .any(|event| matches!(event, Event::AgentPromptCreated(_))),
        "cold replay never resumes provider work"
    );
    resumed.shutdown().expect("shutdown resumed harness");
}

/// Seed one terminal standalone transaction and its session-correlated spend.
/// UI cancellation during reactive compaction publishes one durable Cancelled
/// outcome; a late provider terminal and cold replay cannot duplicate it.
#[test]
fn reactive_context_overflow_ui_cancel_is_terminal_once() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let (agent_id, compact, live_usage);
    {
        let mut h = quiet_provider_harness(&state).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .supports_standalone_compaction = true;
        let cid = ensure_test_user_agent(&mut h);
        seed_reactive_compaction_prefix(&mut h, &cid);
        agent_id = h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .agent_id
            .clone()
            .expect("agent id");
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("overflow".to_owned()))
            .expect("dispatch inference");
        let inference = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(context_overflow_response(&inference))
            .expect("start recovery");
        compact = read_nth_prompt_created(&h, 1);
        let provider = h
            .provider_runtime
            .pending_prompts
            .get(&compact.agent_prompt_id)
            .cloned()
            .expect("provider owner");
        h.handle_cancel_prompt(
            crate::harness::harness_connection_id(),
            &tau_proto::UiCancelPrompt {
                session_id: test_session_id("s1"),
                target_agent_id: Some(crate::parse_agent_id(&agent_id)),
                agent_prompt_id: Some(compact.agent_prompt_id.clone()),
            },
        );
        let mut late = context_overflow_response(&compact);
        late.usage = Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 10,
            response_received_tokens: 2,
            ..Default::default()
        });
        h.handle_provider_response_finished(late)
            .expect("discard late response");
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(
                    event,
                    Event::AgentStandaloneCompactionFailed(failed)
                        if failed.reason
                            == tau_proto::StandaloneCompactionFailureReason::Cancelled
                ))
                .count(),
            1
        );
        let accounting = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id =>
                {
                    Some(accounted)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(accounting.len(), 1);
        assert_eq!(accounting[0].session_id, test_session_id("s1"));
        assert_eq!(
            accounting[0].output,
            tau_proto::StandaloneExecutionOutput::Rejected
        );
        assert!(matches!(
            accounting[0].usage,
            tau_proto::StandaloneExecutionUsage::Unknown
        ));
        assert_eq!(
            accounting[0].finality,
            tau_proto::StandaloneExecutionAccountingFinality::AwaitingCancelledTerminal
        );
        let corrections = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected.agent_prompt_id == compact.agent_prompt_id =>
                {
                    Some(corrected)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(corrections.len(), 1);
        assert!(matches!(
            corrections[0].usage,
            tau_proto::StandaloneExecutionUsage::Known(_)
        ));
        let original =
            Event::ProviderStandaloneExecutionAccountingCorrected(corrections[0].clone());
        let mut forged = corrections[0].clone();
        forged.usage = tau_proto::StandaloneExecutionUsage::Unknown;
        forged.estimated_api_cost_increment = None;
        assert!(
            crate::harness::interception::immutable_protected_fact_was_modified(
                &original,
                &Event::ProviderStandaloneExecutionAccountingCorrected(forged)
            ),
            "interception cannot replace correction payload"
        );
        h.handle_extension_event(provider.as_str(), TestProtocolItem::Event(original))
            .expect("direct canonical authoring is ignored");
        assert_eq!(
            event_log_events(&h)
                .iter()
                .filter(|event| matches!(
                    event,
                    Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                        if corrected.agent_prompt_id == compact.agent_prompt_id
                ))
                .count(),
            1,
            "configured provider cannot author a canonical correction directly"
        );
        live_usage = h.session_runtime.current_session_state.token_usage.clone();
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");
    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert!(
        !event_log_events(&resumed).iter().any(|event| matches!(
            event,
            Event::AgentPromptStarted(prompt)
                if prompt.agent_prompt_id == compact.agent_prompt_id
        )),
        "terminal cancelled compaction is not replay-dispatched"
    );
    assert!(
        resumed
            .agent_runtime
            .agent_watch
            .provider_status
            .get(agent_id.as_str())
            .is_some_and(|status| matches!(
                status.state,
                tau_proto::AgentWatchProviderState::Blocked { .. }
            )),
        "a durable cancelled terminal must replay as paused"
    );
    assert_eq!(
        resumed
            .session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        1,
        "the correction must not count a second standalone request"
    );
    assert_eq!(
        resumed
            .session_runtime
            .current_session_state
            .token_usage
            .total
            .sent_tokens,
        10
    );
    assert_eq!(live_usage.total.requests, 2);
    resumed.shutdown().expect("shutdown");
}

/// A dispatched cancellation with no later provider terminal still counts one
/// unknown request, and restart restores no authority to correct it.
#[test]
fn dispatched_cancel_without_terminal_replays_awaiting_accounting() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let prompt_id;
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
        let cid = ensure_test_user_agent(&mut h);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(agent_id.as_str()),
        );
        let compact = read_nth_prompt_created(&h, 0);
        prompt_id = compact.agent_prompt_id.clone();
        h.handle_cancel_prompt(
            crate::harness::harness_connection_id(),
            &tau_proto::UiCancelPrompt {
                session_id: test_session_id("s1"),
                target_agent_id: Some(agent_id),
                agent_prompt_id: Some(prompt_id.clone()),
            },
        );
        let accounted = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == prompt_id =>
                {
                    Some(accounted)
                }
                _ => None,
            })
            .expect("awaiting accounting");
        assert_eq!(
            accounted.finality,
            tau_proto::StandaloneExecutionAccountingFinality::AwaitingCancelledTerminal
        );
        assert!(matches!(
            accounted.usage,
            tau_proto::StandaloneExecutionUsage::Unknown
        ));
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .requests,
            1
        );
        h.shutdown().expect("shutdown");
    }
    wait_for_session_unlock(&state, "s1");
    let mut resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert_eq!(
        resumed
            .session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        1
    );
    assert!(
        !resumed
            .prompt_coordination
            .standalone_accounting
            .owners
            .contains_key(&prompt_id),
        "durable awaiting state must not recreate live provider authority"
    );
    resumed.shutdown().expect("shutdown resumed harness");
}

/// Provider disconnect and graceful shutdown close every still-dispatched
/// standalone owner as one final Unknown request before authority disappears.
#[test]
fn provider_loss_and_shutdown_finalize_active_standalone_accounting() {
    for teardown in ["provider_disconnect", "agent_unload", "shutdown"] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let prompt_id;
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
            let cid = ensure_test_user_agent(&mut h);
            let agent_id = durable_agent_id_for_conversation(&h, &cid);
            h.handle_compact_request(
                crate::harness::harness_connection_id(),
                test_session_id("s1"),
                Some(agent_id.as_str()),
            );
            let compact = read_nth_prompt_created(&h, 0);
            prompt_id = compact.agent_prompt_id.clone();
            let provider = h
                .provider_runtime
                .pending_prompts
                .get(&prompt_id)
                .cloned()
                .expect("provider owner");
            let unload_interceptor = "active-accounting-unload-interceptor";
            if teardown == "agent_unload" {
                connect_test_tool(&mut h, unload_interceptor);
                h.handle_extension_event(
                    unload_interceptor,
                    TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                        selectors: vec![EventSelector::Exact(
                            tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED,
                        )],
                        priority: InterceptionPriority::new(0),
                    })),
                )
                .expect("register unload accounting interceptor");
            }
            if teardown != "shutdown" {
                if teardown == "provider_disconnect" {
                    h.handle_disconnect(&provider);
                } else {
                    h.remove_agent(&cid);
                    assert!(
                        h.runtime_io.publication.pending_intercept.is_some(),
                        "unload must wait for parked accounting"
                    );
                    assert!(h.agent_runtime.agent_registry.agents.contains_key(&cid));
                    h.handle_extension_event(
                        unload_interceptor,
                        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                            action: InterceptAction::Pass(None),
                        })),
                    )
                    .expect("commit accounting before unload");
                }
                let accounted = h
                    .session_runtime
                    .agent_store
                    .snapshot_agent_events_for_test(agent_id.as_str())
                    .expect("agent events")
                    .into_iter()
                    .find_map(|record| match record.event {
                        Event::ProviderStandaloneExecutionAccounted(accounted)
                            if accounted.agent_prompt_id == prompt_id =>
                        {
                            Some(accounted)
                        }
                        _ => None,
                    })
                    .expect("disconnect accounting");
                assert_eq!(
                    accounted.finality,
                    tau_proto::StandaloneExecutionAccountingFinality::Final
                );
                assert!(matches!(
                    accounted.usage,
                    tau_proto::StandaloneExecutionUsage::Unknown
                ));
                h.shutdown().expect("shutdown after provider loss");
            } else {
                h.shutdown().expect("graceful shutdown");
            }
        }
        wait_for_session_unlock(&state, "s1");
        let mut resumed =
            quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
                .expect("resume");
        assert_eq!(
            resumed
                .session_runtime
                .current_session_state
                .token_usage
                .total
                .requests,
            1,
            "{teardown}"
        );
        assert!(
            !resumed
                .prompt_coordination
                .standalone_accounting
                .owners
                .contains_key(&prompt_id)
        );
        resumed.shutdown().expect("shutdown resumed harness");
    }
}

/// Lifecycle loss after a cancellation-time initial uses the sole Unknown
/// correction to revoke authority without counting another request.
#[test]
fn lifecycle_loss_finalizes_awaiting_cancellation_without_second_request() {
    for teardown in ["provider_disconnect", "agent_unload", "shutdown"] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let (prompt_id, durable_agent_id);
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
            let cid = ensure_test_user_agent(&mut h);
            let agent_id = durable_agent_id_for_conversation(&h, &cid);
            durable_agent_id = agent_id.clone();
            h.handle_compact_request(
                crate::harness::harness_connection_id(),
                test_session_id("s1"),
                Some(agent_id.as_str()),
            );
            let compact = read_nth_prompt_created(&h, 0);
            prompt_id = compact.agent_prompt_id.clone();
            let provider = h
                .provider_runtime
                .pending_prompts
                .get(&prompt_id)
                .cloned()
                .expect("provider owner");
            h.publish_awaiting_cancelled_standalone_accounting(&prompt_id);
            match teardown {
                "provider_disconnect" => h.handle_disconnect(&provider),
                "agent_unload" => h.remove_agent(&cid),
                "shutdown" => {}
                _ => unreachable!("fixed teardown cases"),
            }
            h.shutdown().expect("shutdown after lifecycle loss");
        }
        wait_for_session_unlock(&state, "s1");
        let mut resumed =
            quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
                .expect("resume");
        let records = resumed
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(durable_agent_id.as_str())
            .expect("agent events");
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(
                    &record.event,
                    Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                        if corrected.agent_prompt_id == prompt_id
                            && matches!(
                                corrected.usage,
                                tau_proto::StandaloneExecutionUsage::Unknown
                            )
                ))
                .count(),
            1,
            "{teardown}"
        );
        assert_eq!(
            resumed
                .session_runtime
                .current_session_state
                .token_usage
                .total
                .requests,
            1,
            "{teardown}"
        );
        resumed.shutdown().expect("shutdown resumed harness");
    }
}

/// Unload must wait when terminal accounting was already parked before the
/// unload request removed its live owner.
#[test]
fn unload_waits_for_preparked_terminal_accounting() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    let interceptor = "preparked-terminal-accounting";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register accounting interceptor");
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid terminal"),
    )
    .expect("park terminal accounting");
    h.remove_agent(&cid);
    assert!(h.agent_runtime.agent_registry.agents.contains_key(&cid));
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit terminal accounting");
    assert!(
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent_id.as_str())
            .expect("agent events")
            .iter()
            .any(|record| matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            ))
    );
    h.shutdown().expect("shutdown");
}

/// An unload barrier remains until every accounting obligation for one agent
/// commits, even when one closure parks the others behind interception.
#[test]
fn unload_waits_for_all_standalone_accounting_obligations() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let first = read_nth_prompt_created(&h, 0);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id.clone()),
            agent_prompt_id: Some(first.agent_prompt_id.clone()),
        },
    );
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let second = read_nth_prompt_created(&h, 1);
    let interceptor = "multiple-accounting-unload";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Prefix(
                "provider.standalone_execution".to_owned(),
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register accounting interceptor");
    h.remove_agent(&cid);
    assert!(h.agent_runtime.agent_registry.agents.contains_key(&cid));
    while h.runtime_io.publication.pending_intercept.is_some() {
        h.handle_extension_event(
            interceptor,
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("advance accounting interception");
    }
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events");
    for prompt_id in [&first.agent_prompt_id, &second.agent_prompt_id] {
        assert!(records.iter().any(|record| match &record.event {
            Event::ProviderStandaloneExecutionAccounted(accounted) => {
                &accounted.agent_prompt_id == prompt_id
            }
            Event::ProviderStandaloneExecutionAccountingCorrected(corrected) => {
                &corrected.agent_prompt_id == prompt_id
            }
            _ => false,
        }));
    }
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        2
    );
    h.shutdown().expect("shutdown");
}

/// Retrying two append-rejected accounting closures keeps the second visible
/// to the unload barrier while the first commits.
#[test]
fn unload_waits_for_dual_retained_accounting_retry_batch() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let first = read_nth_prompt_created(&h, 0);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id.clone()),
            agent_prompt_id: Some(first.agent_prompt_id.clone()),
        },
    );
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let second = read_nth_prompt_created(&h, 1);
    reject_semantic_admissions(&h, 2);
    h.remove_agent(&cid);
    assert_eq!(
        h.prompt_coordination.standalone_accounting.retained.len(),
        2
    );
    assert!(h.agent_runtime.agent_registry.agents.contains_key(&cid));
    h.retry_pending_agent_publications();
    assert!(
        h.prompt_coordination
            .standalone_accounting
            .retained
            .is_empty()
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events");
    for prompt_id in [&first.agent_prompt_id, &second.agent_prompt_id] {
        assert!(records.iter().any(|record| match &record.event {
            Event::ProviderStandaloneExecutionAccounted(accounted) => {
                &accounted.agent_prompt_id == prompt_id
            }
            Event::ProviderStandaloneExecutionAccountingCorrected(corrected) => {
                &corrected.agent_prompt_id == prompt_id
            }
            _ => false,
        }));
    }
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        2
    );
    h.shutdown().expect("shutdown");
}

/// Final shutdown must force-pass an accounting fact parked at an interceptor
/// and commit that exact fact once before retiring the session.
#[test]
fn parked_standalone_accounting_is_force_settled_during_shutdown() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    let interceptor = "parked-accounting-shutdown";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register accounting interceptor");
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid compact response"),
    )
    .expect("park accounting publication");
    assert!(h.has_unsettled_standalone_accounting_publication());
    let expected = h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .expect("parked accounting")
        .event
        .clone();

    h.shutdown()
        .expect("shutdown force-passes canonical accounting");
    assert!(!h.has_unsettled_standalone_accounting_publication());
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            ))
            .count(),
        1
    );
    let committed = event_log_events(&h)
        .into_iter()
        .find(|event| match event {
            Event::ProviderStandaloneExecutionAccounted(accounted) => {
                accounted.agent_prompt_id == compact.agent_prompt_id
            }
            _ => false,
        })
        .expect("committed accounting");
    assert_eq!(committed, expected);
}

/// Final shutdown must drain an accounting fact queued behind an unrelated
/// parked publication through the same bounded force-pass sequence.
#[test]
fn deferred_standalone_accounting_is_force_settled_during_shutdown() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    let interceptor = "deferred-accounting-shutdown";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![
                EventSelector::Exact(tau_proto::EventName::HARNESS_NOTICE),
                EventSelector::Exact(tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED),
            ],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register publication interceptor");
    h.publish_event(
        None,
        Event::HarnessNotice(tau_proto::HarnessNotice {
            kind: tau_proto::notice_kind::HARNESS_NOTICE.to_owned(),
            message: "park before accounting".to_owned(),
            level: tau_proto::NoticeLevel::Info,
            purpose: tau_proto::NoticePurpose::Diagnostic,
        }),
    );
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid compact response"),
    )
    .expect("queue accounting behind parked notice");
    let expected = h
        .runtime_io
        .publication
        .deferred
        .iter()
        .find_map(|publish| {
            matches!(
                publish.event(),
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            )
            .then(|| publish.event().clone())
        })
        .expect("deferred accounting");

    h.shutdown()
        .expect("shutdown drains and force-passes deferred accounting");
    assert_eq!(
        event_log_events(&h)
            .into_iter()
            .filter(|event| event == &expected)
            .count(),
        1
    );
}

/// Settling a parked retry observation must still close the next current
/// attempt as Final Unknown before shutdown retires its owner.
#[test]
fn parked_retry_accounting_is_followed_by_final_shutdown_closure() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    let interceptor = "parked-retry-accounting-shutdown";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register accounting interceptor");
    report_standalone_retry(&mut h, &compact, 1);

    h.shutdown()
        .expect("shutdown settles retry and closes current attempt");
    let events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events");
    let accounting = events
        .iter()
        .filter_map(|record| match &record.event {
            Event::ProviderStandaloneExecutionAccounted(accounted)
                if accounted.agent_prompt_id == compact.agent_prompt_id =>
            {
                Some(accounted)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(accounting.len(), 2);
    assert_eq!(accounting[0].logical_attempt.get(), 1);
    assert_eq!(accounting[1].logical_attempt.get(), 2);
    assert_eq!(
        accounting[1].finality,
        tau_proto::StandaloneExecutionAccountingFinality::Final
    );
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        2
    );
    assert!(
        !h.prompt_coordination
            .standalone_accounting
            .owners
            .contains_key(&compact.agent_prompt_id)
    );
}

/// Settling a parked cancellation initial must still publish its Final Unknown
/// correction when no late terminal arrived before shutdown.
#[test]
fn parked_cancellation_initial_is_followed_by_final_shutdown_correction() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    let interceptor = "parked-cancellation-accounting-shutdown";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register accounting interceptor");
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id.clone()),
            agent_prompt_id: Some(compact.agent_prompt_id.clone()),
        },
    );

    h.shutdown()
        .expect("shutdown settles initial and publishes final correction");
    let events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events");
    let initial = events
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
                        && accounted.finality
                            == tau_proto::StandaloneExecutionAccountingFinality::AwaitingCancelledTerminal
            )
        })
        .expect("cancellation initial");
    let correction = events
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected.agent_prompt_id == compact.agent_prompt_id
                        && corrected.usage == tau_proto::StandaloneExecutionUsage::Unknown
            )
        })
        .expect("final unknown correction");
    assert!(initial < correction);
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        1
    );
    assert!(
        !h.prompt_coordination
            .standalone_accounting
            .owners
            .contains_key(&compact.agent_prompt_id)
    );
}

/// Final shutdown must return an explicit error when its bounded force-pass
/// settlement budget exhausts, retaining the exact accounting fact.
#[test]
fn shutdown_reports_accounting_admission_failure_after_bounded_settlement() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    let interceptor = "rejected-accounting-shutdown";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register accounting interceptor");
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid compact response"),
    )
    .expect("park accounting publication");
    let expected = h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .expect("parked accounting")
        .event
        .clone();
    reject_semantic_admissions(&h, 3);

    let error = h
        .shutdown()
        .expect_err("bounded settlement must report persistent admission failure");
    assert!(
        error
            .to_string()
            .contains("accounting remains uncommitted after final settlement"),
        "{error}"
    );
    assert!(
        h.extensions
            .entries
            .values()
            .all(|entry| entry.in_process_thread.is_none()),
        "failed settlement must still join the provider"
    );
    assert!(
        h.session_runtime
            .store
            .managed_persistence_leases("s1")
            .is_empty(),
        "failed settlement must release session storage"
    );
    assert_eq!(
        h.prompt_coordination.standalone_accounting.retained.len(),
        1
    );
    let retained = h
        .prompt_coordination
        .standalone_accounting
        .retained
        .values()
        .next()
        .expect("exact retained accounting");
    assert_eq!(*retained.publication.approved_event, expected);
    assert!(
        !h.session_runtime.shutdown_published,
        "failed accounting settlement must precede session shutdown publication"
    );
}

/// Final shutdown must force-pass a parked late-terminal correction after its
/// initial cancellation observation, without counting a second request.
#[test]
fn parked_standalone_accounting_correction_is_force_settled_during_shutdown() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id.clone()),
            agent_prompt_id: Some(compact.agent_prompt_id.clone()),
        },
    );
    let interceptor = "parked-accounting-correction-shutdown";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTING_CORRECTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register accounting-correction interceptor");
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid late terminal"),
    )
    .expect("park accounting correction");
    let expected = h
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .expect("parked correction")
        .event
        .clone();

    h.shutdown()
        .expect("shutdown force-passes canonical correction");
    let events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events");
    let initial = events
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            )
        })
        .expect("committed initial");
    let correction = events
        .iter()
        .position(|record| record.event == expected)
        .expect("committed exact correction");
    assert!(initial < correction);
    assert_eq!(
        events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected.agent_prompt_id == compact.agent_prompt_id
            ))
            .count(),
        1
    );
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .requests,
        1
    );
}

/// A bounded retry that commits a retained cancellation initial may unlock a
/// parked correction; the same shutdown must force-pass that correction.
#[test]
fn shutdown_force_settles_correction_unlocked_by_final_retry() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    let compact = read_nth_prompt_created(&h, 0);
    reject_next_semantic_admission(&h);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id.clone()),
            agent_prompt_id: Some(compact.agent_prompt_id.clone()),
        },
    );
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid late terminal"),
    )
    .expect("queue correction behind retained initial");
    let expected = h
        .prompt_coordination
        .standalone_accounting
        .pending_corrections
        .values()
        .next()
        .expect("pending correction")
        .corrected
        .clone();
    let interceptor = "unlocked-accounting-correction-shutdown";
    connect_test_tool(&mut h, interceptor);
    h.handle_extension_event(
        interceptor,
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTING_CORRECTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register correction interceptor");
    reject_next_semantic_admission(&h);

    h.shutdown()
        .expect("bounded retry unlocks and force-passes correction");
    let events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent events");
    let initial = events
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccounted(accounted)
                    if accounted.agent_prompt_id == compact.agent_prompt_id
            )
        })
        .expect("committed initial");
    let correction = events
        .iter()
        .position(|record| {
            matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected == &expected
            )
        })
        .expect("committed exact correction");
    assert!(initial < correction);
    assert_eq!(
        events
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                    if corrected.agent_prompt_id == compact.agent_prompt_id
            ))
            .count(),
        1
    );
    assert!(
        !h.prompt_coordination
            .standalone_accounting
            .owners
            .contains_key(&compact.agent_prompt_id)
    );
}

/// Seed one terminal standalone transaction and its session-correlated spend.
fn append_seed_standalone_accounting(
    store: &mut tau_core::AgentStore,
    session: &str,
    suffix: &str,
    picodollars: u64,
) {
    let agent_id = crate::parse_agent_id("main");
    let session_id = test_session_id(session);
    let prompt_id = test_agent_prompt_id(format!("accounting-{suffix}"));
    let transaction_id = tau_proto::CompactionTransactionId::parse(format!("ct-{suffix}"))
        .expect("valid transaction id");
    let model: tau_proto::ModelId = "test/model".into();
    let rates = tau_proto::EstimatedApiCostRates {
        uncached_input: tau_proto::EstimatedUsdPerMillion::from_micro_usd(1),
        cached_input: tau_proto::EstimatedUsdPerMillion::from_micro_usd(1),
        cache_write_input: None,
        output: tau_proto::EstimatedUsdPerMillion::from_micro_usd(1),
        storage_per_million_token_hour: None,
    };
    let usage = tau_proto::ProviderTokenUsage {
        model: Some(model.clone()),
        prompt_sent_tokens: picodollars,
        ..Default::default()
    };
    append_seed_agent_event(
        store,
        Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
            agent_id: agent_id.clone(),
            transaction_id: transaction_id.clone(),
            compact_prompt_id: prompt_id.clone(),
            cut: tau_proto::AgentHead::Root,
            resume_through: Some(tau_proto::AgentHead::Root),
            model: model.clone(),
            operation: tau_proto::PromptOperation::StandaloneCompaction,
            originator: tau_proto::PromptOriginator::User,
            supersedes: None,
            trigger: tau_proto::StandaloneCompactionTrigger::Manual,
        }),
    );
    append_seed_agent_event(
        store,
        Event::AgentPromptStarted(tau_proto::AgentPromptStarted {
            compaction_recall_blob: None,
            agent_prompt_id: prompt_id.clone(),
            agent_id: agent_id.clone(),
            session_id: session_id.clone(),
            model: model.clone(),
            model_params: None,
            outer_turn_id: None,
            operation: tau_proto::PromptOperation::StandaloneCompaction,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        }),
    );
    append_seed_agent_event(
        store,
        Event::ProviderStandaloneExecutionAccounted(
            tau_proto::ProviderStandaloneExecutionAccounted {
                session_id,
                agent_id: agent_id.clone(),
                agent_prompt_id: prompt_id,
                logical_attempt: tau_proto::ProviderAttempt::ONE,
                transaction_id: transaction_id.clone(),
                model,
                backend: None,
                usage: tau_proto::StandaloneExecutionUsage::Known(usage.clone()),
                estimated_api_cost_rates: Some(rates),
                estimated_api_cost_increment: Some(tau_proto::EstimatedApiCost::for_usage(
                    &usage, rates,
                )),
                output: tau_proto::StandaloneExecutionOutput::Rejected,
                finality: tau_proto::StandaloneExecutionAccountingFinality::Final,
            },
        ),
    );
    append_seed_agent_event(
        store,
        Event::AgentStandaloneCompactionFailed(tau_proto::AgentStandaloneCompactionFailed {
            agent_id,
            transaction_id,
            cut: tau_proto::AgentHead::Root,
            reason: tau_proto::StandaloneCompactionFailureReason::Cancelled,
            resume_through: Some(tau_proto::AgentHead::Root),
            context_retreat: None,
            output_length_continuation: None,
            error_category: None,
            incomplete_response: None,
        }),
    );
}

/// Sequential fixed-session daemons restore only their own accounting and
/// repeated folds stay idempotent.
#[test]
fn standalone_accounting_restore_is_session_scoped_and_idempotent() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut store = project_agent_fixture(&state);
    store
        .append_agent_event_at(
            "parent",
            None,
            tau_core::AgentEventParent::InheritHead,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(tau_proto::AgentCreator::User),
                parent_agent: None,
                agent_id: crate::parse_agent_id("parent"),
                role: "engineer".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
            tau_proto::UnixMicros::now(),
        )
        .expect("seed parent");
    append_seed_agent_event(
        &mut store,
        Event::AgentStarted(tau_proto::AgentStarted {
            creator: Some(tau_proto::AgentCreator::Agent {
                session_id: test_session_id("s1"),
                agent_id: crate::parse_agent_id("parent"),
            }),
            parent_agent: Some(crate::parse_agent_id("metadata-only")),
            agent_id: crate::parse_agent_id("main"),
            role: "engineer".to_owned(),
            display_name: None,
            metadata: Vec::new(),
            ephemeral: false,
        }),
    );
    append_seed_standalone_accounting(&mut store, "s1", "one", 101);
    append_seed_standalone_accounting(&mut store, "s2", "two", 202);
    drop(store);

    for (session, expected_cost) in [("s1", 101), ("s2", 202)] {
        let mut h = quiet_provider_harness_for_with_start_reason_and_storage_mode(
            session,
            &state,
            tau_proto::SessionStartReason::Initial,
            crate::HarnessStorageMode::Durable,
        )
        .expect("start fixed-session incarnation");
        h.publish_event(
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse(format!(
                    "init-{session}"
                ))
                .expect("valid initialization id"),
                session_id: test_session_id(session),
                agent_id: crate::parse_agent_id("main"),
                ephemeral: false,
            }),
        );
        h.restore_standalone_execution_accounting(&[]);
        h.restore_standalone_execution_accounting(&[]);
        h.finalize_restored_standalone_costs();
        h.finalize_restored_standalone_costs();
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .requests,
            1,
            "{session}"
        );
        assert_eq!(
            h.agent_runtime
                .agent_registry
                .cost_ledger
                .self_cost(&crate::parse_agent_id("main"))
                .as_picodollars(),
            expected_cost,
            "{session}"
        );
        assert_eq!(
            h.agent_runtime
                .agent_registry
                .cost_ledger
                .creator_subtree_cost(&crate::parse_agent_id("parent"))
                .as_picodollars(),
            if session == "s1" { expected_cost } else { 0 },
        );
        assert_eq!(
            h.agent_runtime
                .agent_registry
                .cost_ledger
                .creator_subtree_cost(&crate::parse_agent_id("metadata-only"))
                .as_picodollars(),
            0,
        );
        h.shutdown().expect("shutdown fixed-session incarnation");
        wait_for_session_unlock(&state, session);
    }
}
