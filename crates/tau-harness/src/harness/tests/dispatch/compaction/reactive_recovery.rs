//! Reactive compaction recovery tests for ordering, replay, and cancellation.

use super::*;

/// A newer response without usage invalidates the prior measurement. The next
/// rejection counts the full selected branch both live and after cold replay.
#[test]
fn rejection_after_response_without_usage_counts_full_branch_live_and_after_restart() {
    fn prompt_count(h: &Harness) -> usize {
        event_log_count(h, |event| matches!(event, Event::AgentPromptCreated(_)))
    }

    for restart in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path().join("state");
        let mut h = quiet_provider_harness(&state).expect("start");
        let cid = ensure_test_user_agent(&mut h);
        establish_exact_provider_usage(&mut h, &cid, 900);
        let prompt_index = prompt_count(&h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("unmeasured turn".to_owned()))
            .expect("dispatch unmeasured turn");
        let prompt = read_nth_prompt_created(&h, prompt_index);
        h.handle_provider_response_finished(provider_text_response(
            &prompt.agent_prompt_id,
            prompt.agent_id,
            "accepted without usage",
        ))
        .expect("complete without usage");

        if restart {
            h.shutdown().expect("flush and shut down");
            wait_for_session_unlock(&state, "s1");
            h = quiet_provider_harness_with_start_reason(
                &state,
                tau_proto::SessionStartReason::Resume,
            )
            .expect("resume");
        }
        let cid = ensure_test_user_agent(&mut h);
        let prompt_index = prompt_count(&h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("overflow activation".to_owned()))
            .expect("dispatch rejected turn");
        let prompt = read_nth_prompt_created(&h, prompt_index);
        // Rehydration can append fresh initialization context. Compare each
        // dispatch against the exact branch it selected, not the other run.
        let full_branch_bytes = agent_branch_for_conversation(&h, &cid)
            .into_iter()
            .map(|entry| serde_json::to_vec(entry).expect("serialize entry").len() as u64)
            .sum();

        h.handle_provider_response_finished(context_overflow_response(&prompt))
            .expect("accept context rejection");
        let delta = loaded_agent_events(&h, "s1")
            .into_iter()
            .find_map(|event| match event {
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == prompt.agent_prompt_id =>
                {
                    response
                        .context_limit_telemetry
                        .expect("canonical telemetry")
                        .transcript_delta_bytes
                }
                _ => None,
            });
        assert_eq!(
            delta,
            Some(tau_proto::ByteCount::new(full_branch_bytes)),
            "restart={restart}"
        );
        h.shutdown().expect("shutdown");
    }
}

/// A canonical no-output inference rejection commits the harness-authored plan
/// before one durable claim, dispatches one compact request, and continues the
/// owed activation exactly once after the accepted replacement boundary.
///
/// This test cluster covers durable ordering, fail-closed eligibility, replay,
/// crash cuts, and continuation under
/// `SPEC-compaction-and-context-recovery`.
#[test]
fn reactive_context_overflow_recovers_in_durable_order_once() {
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
    info.max_input_tokens = Some(tau_proto::TokenCount::new(900));
    let cid = ensure_test_user_agent(&mut h);
    seed_reactive_compaction_prefix(&mut h, &cid);
    let model: tau_proto::ModelId = "test/model".into();
    let provider_owner = h.provider_runtime.model_routes[&model].clone();
    let serving_model = h
        .provider_runtime
        .models_by_extension
        .get_mut(provider_owner.as_str())
        .expect("provider-owned model snapshot")
        .iter_mut()
        .rfind(|candidate| candidate.id == model)
        .expect("serving model");
    serving_model.est_uncached_input_cost_1m_usd =
        tau_proto::EstimatedUsdPerMillion::checked_from_usd(1);
    serving_model.est_cached_input_cost_1m_usd =
        tau_proto::EstimatedUsdPerMillion::checked_from_usd(1);
    serving_model.est_output_cost_1m_usd = tau_proto::EstimatedUsdPerMillion::checked_from_usd(1);

    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("overflow activation".to_owned()))
        .expect("dispatch inference");
    let inference = read_nth_prompt_created(&h, 0);
    let serving_model = h
        .provider_runtime
        .models_by_extension
        .get_mut(provider_owner.as_str())
        .expect("provider-owned model snapshot")
        .iter_mut()
        .rfind(|candidate| candidate.id == model)
        .expect("serving model");
    serving_model.est_uncached_input_cost_1m_usd =
        tau_proto::EstimatedUsdPerMillion::checked_from_usd(2);
    serving_model.est_cached_input_cost_1m_usd =
        tau_proto::EstimatedUsdPerMillion::checked_from_usd(2);
    serving_model.est_output_cost_1m_usd = tau_proto::EstimatedUsdPerMillion::checked_from_usd(2);
    let turn_generation = h.agent_runtime.agent_registry.agents[&cid]
        .turn
        .turn_generation;
    let mut rejected = context_overflow_response(&inference);
    rejected.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 1_000_000,
        ..tau_proto::ProviderTokenUsage::default()
    });
    rejected.context_limit_telemetry = Some(tau_proto::ContextLimitTelemetry {
        model: "evil/forged".parse().expect("model"),
        operation: tau_proto::PromptOperation::StandaloneCompaction,
        transcript_delta_bytes: Some(tau_proto::ByteCount::new(1)),
        advertised_context_window: Some(tau_proto::TokenCount::new(1)),
        provider_input_tokens: Some(tau_proto::TokenCount::new(1)),
        compaction_threshold: Some(tau_proto::TokenCount::new(1)),
        compaction_policy: tau_proto::ContextLimitCompactionPolicy::Disabled,
        recovery_eligible: false,
        action: tau_proto::ContextLimitAction::Terminal,
        observation: tau_proto::ContextLimitObservation::RejectedAtOrAboveAdvertisedLimit,
    });
    h.handle_provider_response_finished(rejected.clone())
        .expect("plan reactive recovery");
    assert_eq!(
        h.agent_stats_snapshot(&cid)
            .expect("post-rejection stats")
            .estimated_api_cost
            .as_picodollars(),
        1_000_000_000_000,
        "accepted overflow usage uses the inference dispatch snapshot"
    );
    h.handle_provider_response_finished(rejected)
        .expect("ignore duplicate overflow terminal");
    assert_eq!(
        h.agent_stats_snapshot(&cid)
            .expect("post-duplicate stats")
            .estimated_api_cost
            .as_picodollars(),
        1_000_000_000_000,
        "duplicate overflow terminal must not charge twice"
    );
    let compact = read_nth_prompt_created(&h, 1);
    assert_eq!(
        compact.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );

    let events = event_log_events(&h);
    let planned_index = events
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == inference.agent_prompt_id
                        && response.recovery_disposition
                            == tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned
            )
        })
        .expect("planned terminal response");
    let planned = match &events[planned_index] {
        Event::ProviderResponseFinished(response) => response,
        _ => unreachable!("located provider response"),
    };
    let telemetry = planned
        .context_limit_telemetry
        .as_ref()
        .expect("harness attaches dispatch snapshot");
    assert_eq!(telemetry.model, "test/model".parse().expect("model"));
    assert_eq!(telemetry.operation, tau_proto::PromptOperation::Inference);
    assert_eq!(
        telemetry.advertised_context_window,
        Some(tau_proto::TokenCount::new(900))
    );
    assert!(
        telemetry
            .transcript_delta_bytes
            .is_some_and(|bytes| bytes > tau_proto::ByteCount::ZERO)
    );
    assert_eq!(
        telemetry.provider_input_tokens,
        Some(tau_proto::TokenCount::new(1_000_000))
    );
    assert_eq!(
        telemetry.compaction_policy,
        tau_proto::ContextLimitCompactionPolicy::ProviderDefault
    );
    assert_eq!(
        telemetry.observation,
        tau_proto::ContextLimitObservation::RejectedAtOrAboveAdvertisedLimit
    );
    assert!(telemetry.recovery_eligible);
    assert_eq!(
        telemetry.action,
        tau_proto::ContextLimitAction::ReactiveCompactionPlanned
    );
    assert_eq!(
        planned.recovery_disposition,
        tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .context_limits
            .contains_key(&inference.agent_prompt_id),
        "terminal response consumes prompt-local telemetry snapshot"
    );
    let (start_index, start) = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some((index, started)),
            _ => None,
        })
        .expect("reactive start");
    assert!(planned_index < start_index);
    assert!(matches!(
        &start.trigger,
        tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
            failed_agent_prompt_id
        } if failed_agent_prompt_id == &inference.agent_prompt_id
    ));
    assert_eq!(start.compact_prompt_id, compact.agent_prompt_id);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .turn_generation,
        turn_generation
    );
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    assert!(matches!(
        h.agent_runtime.agent_watch.provider_status[agent_id.as_str()].state,
        tau_proto::AgentWatchProviderState::RecoveringContext { .. }
    ));

    let mut compact_response = strict_fake_compact_response(&compact)
        .expect("strict fake provider accepts only a balanced compact timeline");
    compact_response.usage = Some(tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 1_000_000,
        ..tau_proto::ProviderTokenUsage::default()
    });
    h.handle_provider_response_finished(compact_response)
        .expect("accept compact response");
    assert_eq!(
        h.agent_stats_snapshot(&cid)
            .expect("post-compaction stats")
            .estimated_api_cost
            .as_picodollars(),
        3_000_000_000_000,
        "compaction usage uses its fresh $2 dispatch snapshot"
    );
    let continuation = read_nth_prompt_created(&h, 2);
    assert_eq!(
        continuation.operation,
        tau_proto::PromptOperation::Inference
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .turn_generation,
        turn_generation,
        "recovery and continuation remain one logical watched turn"
    );
    assert!(
        !event_log_events(&h)[planned_index..]
            .iter()
            .any(|event| matches!(
                event,
                Event::AgentState(changed)
                    if changed.agent_id.as_str() == agent_id.as_str()
                        && changed.state == tau_proto::AgentRuntimeState::Idle
            )),
        "no turn-stop may be emitted between rejection and continuation"
    );
    assert_eq!(
        event_log_events(&h)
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
        1
    );
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentPromptStarted(prompt)
                    if prompt.operation == tau_proto::PromptOperation::Inference
            ))
            .count(),
        2,
        "original plus exactly one continuation"
    );

    h.handle_provider_response_finished(context_overflow_response(&continuation))
        .expect("fresh post-compaction overflow authorizes another request");
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentStandaloneCompactionStarted(_)))
            .count(),
        2,
        "fresh no-output rejection authorizes another compaction"
    );
    h.shutdown().expect("shutdown");
}

/// Provider-authored disposition, semantic streamed output, final output,
/// disabled policy, unsupported capability, and model mismatch must all fail
/// closed without publishing a reactive transaction.
#[test]
fn reactive_context_overflow_eligibility_fails_closed() {
    #[derive(Clone, Copy)]
    enum Case {
        ForgedDisposition,
        StreamedOutput,
        SuppressedOutput,
        FinalOutput,
        ToolOutput,
        Disabled,
        Unsupported,
        ModelMismatch,
        CurrentModelMismatch,
        BranchMismatch,
    }
    for case in [
        Case::ForgedDisposition,
        Case::StreamedOutput,
        Case::SuppressedOutput,
        Case::FinalOutput,
        Case::ToolOutput,
        Case::Disabled,
        Case::Unsupported,
        Case::ModelMismatch,
        Case::CurrentModelMismatch,
        Case::BranchMismatch,
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("test model")
            .supports_standalone_compaction =
            !matches!(case, Case::Unsupported | Case::ForgedDisposition);
        if matches!(case, Case::Disabled) {
            let role = h.config.selected_role.clone();
            h.config
                .available_roles
                .entry(role)
                .or_default()
                .inference_compaction = Some(path_tau_config_settings::RoleCompaction::Disabled);
        }
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("overflow".to_owned()))
            .expect("dispatch inference");
        let prompt = read_nth_prompt_created(&h, 0);
        if matches!(case, Case::StreamedOutput | Case::SuppressedOutput) {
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
                        deltas: vec![if matches!(case, Case::SuppressedOutput) {
                            tau_proto::ProviderResponseTextDelta::Suppressed
                        } else {
                            tau_proto::ProviderResponseTextDelta::Message {
                                output_index: 0,
                                text: "accepted partial output".to_owned(),
                                phase: None,
                            }
                        }],
                        compaction: None,
                        status: None,
                        response_stats: None,
                        originator: prompt.originator.clone(),
                    },
                )),
            )
            .expect("ingest semantic stream delta");
        }
        if matches!(case, Case::ModelMismatch) {
            h.prompt_coordination
                .prompt_runtime
                .models
                .insert(prompt.agent_prompt_id.clone(), "provider/other".into());
        }
        if matches!(case, Case::CurrentModelMismatch) {
            let mut other = h
                .provider_runtime
                .model_info
                .get(&"test/model".into())
                .expect("test model")
                .clone();
            other.id = "provider/other".into();
            h.provider_runtime
                .model_info
                .insert(other.id.clone(), other);
            h.config.selected_model = Some("provider/other".into());
        }
        if matches!(case, Case::BranchMismatch) {
            h.publish_for_agent(
                &cid,
                Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                    agent_id: prompt.agent_id.clone(),
                    head: tau_proto::AgentHead::Root,
                }),
            );
        }
        let mut response = context_overflow_response(&prompt);
        if matches!(case, Case::FinalOutput) {
            response
                .output_items
                .push(ContextItem::Message(MessageItem {
                    provider_content: Vec::new(),
                    role: ContextRole::Assistant,
                    content: vec![ContentPart::Text {
                        text: "partial".to_owned(),
                    }],
                    phase: None,
                    responses_raw_json: None,
                }));
        }
        if matches!(case, Case::ToolOutput) {
            response
                .output_items
                .push(ContextItem::ToolCall(ToolCallItem {
                    call_id: "call-overflow".into(),
                    name: ToolName::new("ignored"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: CborValue::Map(Vec::new()),
                    raw_arguments_json: None,
                    responses_envelope: None,
                }));
            response.stop_reason = tau_proto::ProviderStopReason::ToolCalls;
        }
        if matches!(case, Case::ForgedDisposition) {
            response.recovery_disposition =
                tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned;
        }
        h.handle_provider_response_finished(response)
            .expect("terminal handling");
        assert!(
            !event_log_events(&h)
                .iter()
                .any(|event| matches!(event, Event::AgentStandaloneCompactionStarted(_))),
            "ineligible case must not compact"
        );
        if matches!(case, Case::ForgedDisposition) {
            assert!(event_log_events(&h).iter().any(|event| matches!(
                event,
                Event::ProviderResponseFinished(finished)
                    if finished.agent_prompt_id == prompt.agent_prompt_id
                        && finished.recovery_disposition
                            == tau_proto::ContextRecoveryDisposition::None
            )));
        }
        h.shutdown().expect("shutdown");
    }
}

/// Replay after the planned terminal response but before its claim must restore
/// the runtime route first, publish one claim, and dispatch one compact prompt.
#[test]
fn reactive_context_overflow_replay_claims_and_dispatches_once() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let mut h = quiet_provider_harness(&state).expect("start");
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    h.config.selected_model = Some("provider-b/model".into());
    let agent_id = tau_proto::AgentId::parse("main").expect("agent id");
    h.publish_event(
        None,
        Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
            main: false,
            agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                .expect("test identifier must be valid"),

            session_id: test_session_id("s1"),
            agent_id: agent_id.clone(),
            ephemeral: false,
        }),
    );
    let mut store = project_agent_fixture(&state);
    append_seed_agent_event(
        &mut store,
        Event::AgentStarted(tau_proto::AgentStarted {
            creator: Some(tau_proto::AgentCreator::default()),

            parent_agent: None,
            agent_id: agent_id.clone(),
            role: "engineer".to_owned(),
            display_name: None,
            metadata: Vec::new(),
            ephemeral: false,
        }),
    );
    append_seed_agent_event(
        &mut store,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            agent_id: agent_id.clone(),
            inference_activation: true,
            text: "owed activation".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    let through = tau_proto::AgentHead::Node(
        store
            .agent("main")
            .and_then(tau_core::AgentTree::head)
            .expect("head"),
    );
    let prompt_id = test_agent_prompt_id("ap-main-overflow");
    append_seed_agent_event(
        &mut store,
        Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
            output_length_continuation: None,
            agent_id: agent_id.clone(),
            transaction_id: None,
            agent_prompt_id: prompt_id.clone(),
            through,
            model: "provider-b/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
        }),
    );
    let planned = ProviderResponseFinished {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: prompt_id,
        agent_id,
        output_items: Vec::new(),
        stop_reason: tau_proto::ProviderStopReason::Error,
        error: Some("bounded".to_owned()),
        failure_kind: Some(tau_proto::ProviderFailureKind::ContextWindowExceeded),
        context_limit_telemetry: None,
        interrupted_retry: false,
        accepted_trailer_text: Vec::new(),
        full_tool_call_displays: Vec::new(),
        streamed_tool_items: Vec::new(),
        final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned,
        originator: tau_proto::PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    };
    append_seed_agent_event(&mut store, Event::ProviderResponseFinished(planned));
    drop(store);

    let mut capable = h
        .provider_runtime
        .model_info
        .get(&"test/model".into())
        .expect("test model")
        .clone();
    capable.id = "provider-b/model".into();
    let provider_owner = h.provider_runtime.model_routes[&"test/model".into()].to_string();
    h.rehydrate_agents_from_session()
        .expect("rehydrate authorized history");
    let restored_cid = h.agent_runtime.agent_registry.agent_routes["main"].clone();
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&restored_cid)
        .expect("restored agent")
        .identity
        .model_override = Some("provider-b/model".into());
    let mut unrelated = capable.clone();
    unrelated.id = "provider-a/other".into();
    h.publish_provider_models_update(
        &crate::test_connection_id("provider-a"),
        tau_proto::ExtensionName::parse("provider-a")
            .expect("test extension name must satisfy the identifier grammar"),
        tau_proto::ProviderModelsDeclared {
            models: vec![unrelated],
        },
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&restored_cid]
            .dispatch
            .activation_dispatch,
        crate::agent::ActivationDispatchState::ContextRecoveryPending { .. }
    ));
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentStandaloneCompactionStarted(_)))
    );
    h.publish_provider_models_update(
        &crate::test_connection_id(&provider_owner),
        crate::test_extension_name(provider_owner.clone()),
        tau_proto::ProviderModelsDeclared {
            models: vec![capable],
        },
    );
    h.drain_publish_idle_dispatches();
    assert!(
        matches!(
            h.agent_runtime.agent_registry.agents[&restored_cid]
                .dispatch
                .activation_dispatch,
            crate::agent::ActivationDispatchState::Running { .. }
        ),
        "{:?}",
        h.agent_runtime.agent_registry.agents[&restored_cid]
            .dispatch
            .activation_dispatch
    );
    assert_eq!(
        event_log_events(&h)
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
        1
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
        1
    );
    h.shutdown().expect("shutdown");
}

/// Authoritative replay drift terminalizes a real correlated transaction,
/// exposes blocked status, and leaves explicit manual compaction usable.
#[test]
fn reactive_context_overflow_replay_drift_allows_manual_compact() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    seed_main_agent_loaded(&state);
    let agent_id = tau_proto::AgentId::parse("main").expect("agent id");
    let mut store = project_agent_fixture(&state);
    append_seed_agent_event(
        &mut store,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            agent_id: agent_id.clone(),
            inference_activation: true,
            text: "owed".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    let through = tau_proto::AgentHead::Node(
        store
            .agent("main")
            .and_then(tau_core::AgentTree::head)
            .expect("head"),
    );
    let prompt_id = test_agent_prompt_id("ap-main-drift");
    append_seed_agent_event(
        &mut store,
        Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
            output_length_continuation: None,
            agent_id: agent_id.clone(),
            transaction_id: None,
            agent_prompt_id: prompt_id.clone(),
            through,
            model: "provider-b/model".into(),
            operation: tau_proto::PromptOperation::Inference,
            activation_cut: tau_proto::AgentHead::Root,
        }),
    );
    append_seed_agent_event(
        &mut store,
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
            error: Some("bounded".to_owned()),
            failure_kind: Some(tau_proto::ProviderFailureKind::ContextWindowExceeded),
            context_limit_telemetry: None,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition: tau_proto::FinalStatusDisposition::Accepted,
            recovery_disposition: tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned,
            originator: tau_proto::PromptOriginator::User,
            usage: None,
            compaction_original_input_tokens: None,
            compaction_output_tokens: None,
            backend: None,
            provider_attempt: Default::default(),
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    );
    drop(store);

    let mut h =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let unsupported = h
        .provider_runtime
        .model_info
        .get(&"test/model".into())
        .expect("test model")
        .clone();
    h.publish_provider_models_update(
        &crate::test_connection_id("provider-recovery-owner"),
        tau_proto::ExtensionName::parse("provider-recovery-owner")
            .expect("test extension name must satisfy the identifier grammar"),
        tau_proto::ProviderModelsDeclared {
            models: vec![unsupported],
        },
    );
    assert!(
        h.agent_runtime
            .agent_watch
            .provider_status
            .get("main")
            .is_none_or(|status| !matches!(
                status.state,
                tau_proto::AgentWatchProviderState::Blocked { .. }
            )),
        "terminal recovery drift must not leave the agent blocked"
    );
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some("main"),
    );
    assert_eq!(
        read_nth_prompt_created(&h, 0).operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    h.shutdown().expect("shutdown");
}

/// A delegated side conversation whose reactive compact fails must return one
/// safe terminal result and detach instead of leaving `agent_start` pending.
#[test]
fn reactive_context_overflow_side_failure_completes_request() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    h.handle_start_agent_request(
        &crate::test_connection_id(HARNESS_CONNECTION_ID),
        ext_query("q-reactive-failure"),
    )
    .expect("start side agent");
    let side_cid = ext_query_cid(&h, "q-reactive-failure").expect("side agent");
    let inference = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(context_overflow_response(&inference))
        .expect("start recovery");
    let compact = read_nth_prompt_created(&h, 1);
    let mut failed = context_overflow_response(&compact);
    failed.failure_kind = None;
    h.handle_provider_response_finished(failed)
        .expect("fail compact");

    assert!(
        !h.agent_runtime
            .agent_registry
            .agents
            .contains_key(&side_cid)
    );
    let results: Vec<_> = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::StartAgentResult(result) if result.query_id == "q-reactive-failure" => {
                Some(result)
            }
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].error.as_deref(),
        Some("provider failure: compaction")
    );
    assert!(
        !serde_json::to_string(&results[0])
            .expect("serialize result")
            .contains("bounded context rejection")
    );
    h.shutdown().expect("shutdown");
}

/// A crash with the reactive compact claim committed but no terminal result
/// records Interrupted on replay and never redispatches the ambiguous request.
#[test]
fn reactive_context_overflow_claimed_crash_is_not_redispatched() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let compact_prompt_id;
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
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("overflow".to_owned()))
            .expect("dispatch inference");
        let inference = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(context_overflow_response(&inference))
            .expect("claim recovery");
        compact_prompt_id = read_nth_prompt_created(&h, 1).agent_prompt_id;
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
                if prompt.agent_prompt_id == compact_prompt_id
        )),
        "ambiguous compact request is never replayed"
    );
    let tree = resumed.session_runtime.agent_store.agent(
        resumed
            .agent_runtime
            .agent_registry
            .agent_routes
            .keys()
            .next()
            .expect("restored durable agent"),
    );
    assert!(matches!(
        tree.and_then(tau_core::AgentTree::standalone_compaction_recovery),
        Some(tau_core::StandaloneCompactionRecovery::Blocked { failed, .. })
            if failed.reason == tau_proto::StandaloneCompactionFailureReason::Interrupted
    ));
    resumed.shutdown().expect("shutdown");
}

/// The cut includes current eligible activation; facts committed during the
/// request remain unsummarized suffix rather than triggering a second pass.
#[test]
fn reactive_context_overflow_includes_activation_and_preserves_late_suffix() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            agent_id: agent_id.clone(),
            inference_activation: false,
            text: "stable prefix".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    let prefix = tau_proto::AgentHead::Node(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .head
            .expect("stable prefix"),
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("activation A".to_owned()))
        .expect("dispatch inference");
    let inference = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(context_overflow_response(&inference))
        .expect("start recovery");
    let compact = read_nth_prompt_created(&h, 1);
    let start = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some(started),
            _ => None,
        })
        .expect("start");
    assert_ne!(start.cut, prefix);
    assert!(
        serde_json::to_string(&compact.context)
            .expect("context")
            .contains("activation A")
    );
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            agent_id: crate::parse_agent_id(&agent_id),
            inference_activation: false,
            text: "suffix B".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact)
            .expect("strict fake provider accepts the corrected mixed-round cut"),
    )
    .expect("accept compact");
    let continuation = read_nth_prompt_created(&h, 2);
    let context = serde_json::to_string(&continuation.context).expect("context");
    assert_eq!(context.matches("activation A").count(), 0);
    assert_eq!(context.matches("suffix B").count(), 1);
    h.shutdown().expect("shutdown");
}
/// Coalesced wakes retain their original activation checkpoint while all of
/// their eligible content participates in the next full-context compact
/// request.
#[test]
fn reactive_compaction_includes_coalesced_agent_message_wakes() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: crate::parse_agent_id(&agent_id),
            text: "stable prefix".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    let prefix = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("prefix");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .turn
        .turn_state = AgentTurnState::AgentThinking {
        agent_prompt_id: test_agent_prompt_id("busy-before-wakes"),
    };
    for (message_id, body) in [
        ("coalesced-message-one", "coalesced body one"),
        ("coalesced-message-two", "coalesced body two"),
    ] {
        h.publish_event(
            Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
            Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                delivery_delay: None,
                peer_address: None,
                intended_recipient: None,
                route_request: None,
                peer_review: None,
                message_id: tau_proto::AgentMessageId::parse(message_id)
                    .expect("test identifier must satisfy its grammar"),
                sender_id: crate::parse_agent_id("manager"),
                sender_session_id: None,
                cli_origin: None,
                recipient_id: crate::parse_agent_id(&agent_id),
                kind: tau_proto::AgentMessageKind::Message,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: body.to_owned().into(),
            }),
        );
    }
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_message_wakes
            .len(),
        2
    );
    let captured_cut = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("last message wake");
    h.publish_for_agent(
        &cid,
        Event::AgentPromptSubmitted(tau_proto::AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: true,
            agent_id: crate::parse_agent_id(&agent_id),
            text: "mixed activation after coalesced wakes".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: tau_proto::PromptMessageClass::User,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: tau_proto::PromptSubmissionSource::HumanUi,
            display_name: None,
            ctx_id: None,
        }),
    );
    let through = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("second wake head");
    h.set_agent_turn_state(&cid, AgentTurnState::Idle);
    h.drain_publish_idle_dispatches();
    h.try_advance_queue();
    let inference = read_nth_prompt_created(&h, 0);
    let checkpoint = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentInferenceDispatchStarted(checkpoint)
                if checkpoint.agent_prompt_id == inference.agent_prompt_id =>
            {
                Some(checkpoint)
            }
            _ => None,
        })
        .expect("activation checkpoint");
    assert_eq!(
        checkpoint.activation_cut,
        tau_proto::AgentHead::Node(prefix)
    );
    assert_ne!(
        checkpoint.activation_cut,
        tau_proto::AgentHead::Node(captured_cut)
    );
    assert_eq!(
        before_discovery_head(&h, &checkpoint.agent_id, checkpoint.through),
        tau_proto::AgentHead::Node(through)
    );
    h.handle_provider_response_finished(context_overflow_response(&inference))
        .expect("start reactive compaction");
    let compact = read_nth_prompt_created(&h, 1);
    let started = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some(started),
            _ => None,
        })
        .expect("reactive compaction start");
    assert_ne!(started.cut, tau_proto::AgentHead::Node(prefix));
    let compact_context = serde_json::to_string(&compact.context).expect("context");
    for marker in [
        "coalesced body one",
        "coalesced body two",
        "mixed activation after coalesced wakes",
    ] {
        assert_eq!(compact_context.matches(marker).count(), 1, "{marker}");
    }
    h.handle_provider_response_finished(
        strict_fake_compact_response(&compact).expect("valid compact response"),
    )
    .expect("finish compaction");
    let continuation = read_nth_prompt_created(&h, 2);
    let context = serde_json::to_string(&continuation.context).expect("context");
    assert_eq!(context.matches("coalesced body one").count(), 0);
    assert_eq!(context.matches("coalesced body two").count(), 0);
    assert_eq!(
        context
            .matches("mixed activation after coalesced wakes")
            .count(),
        0
    );
    h.shutdown().expect("shutdown");
}
/// Unrelated UI creates preserve both a retained reactive start and its
/// running compact. Explicit cancellation alone publishes the watch pause.
#[test]
fn ui_create_preserves_reactive_side_work_until_explicit_cancel() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    h.handle_start_agent_request(
        &crate::test_connection_id(HARNESS_CONNECTION_ID),
        ext_query("q-preempt-reactive"),
    )
    .expect("start extension side agent");
    let side_cid = ext_query_cid(&h, "q-preempt-reactive").expect("side agent retained");
    let side_id = durable_agent_id_for_conversation(&h, &side_cid).to_string();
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
        &side_id,
        true,
        tau_proto::AgentWatchUpdateCause::AgentWatchEnable,
    );
    let inference = read_nth_prompt_created(&h, 0);
    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("owner")
        .reject_admissions_after_for_test(1, 1);
    h.handle_provider_response_finished(context_overflow_response(&inference))
        .expect("retain recovery start");
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&side_cid]
            .dispatch
            .activation_dispatch,
        ActivationDispatchState::ContextRecoveryClaimPending { .. }
    ));
    targeted_cancel::reject_stale(&mut h, &side_cid, test_agent_prompt_id("previous"));
    create_unrelated_agent(&mut h, "during-claim");
    h.retry_pending_agent_publish_completion(&side_cid);
    let compact = read_nth_prompt_created(&h, 2);
    assert_eq!(compact.agent_id, inference.agent_id);
    create_unrelated_agent(&mut h, "during-compact");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&side_cid]
            .dispatch
            .in_flight_prompt
            .as_ref(),
        Some(&compact.agent_prompt_id)
    );
    assert!(matches!(
        h.agent_runtime.agent_watch.provider_status[&side_id].state,
        tau_proto::AgentWatchProviderState::RecoveringContext { attempt: 1 }
    ));
    let watcher_provider_status_count = |h: &Harness| {
        session_agent_message_received_events(h)
            .into_iter()
            .filter(|message| {
                message.kind == tau_proto::AgentMessageKind::WatchProviderStatus
                    && message.recipient_id.as_str() == watcher_id
            })
            .count()
    };
    assert_eq!(watcher_provider_status_count(&h), 1);
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: test_session_id("s1"),
            target_agent_id: Some(compact.agent_id.clone()),
            agent_prompt_id: Some(compact.agent_prompt_id.clone()),
        },
    );
    assert!(
        h.agent_runtime
            .agent_watch
            .provider_status
            .contains_key(&side_id),
        "reactive cancellation must replace recovery with a durable-derived pause"
    );
    assert_eq!(
        watcher_provider_status_count(&h),
        2,
        "cancellation publishes one blocked transition"
    );
    h.set_agent_watch(
        &late_id,
        &side_id,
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
        "warm late watcher receives the current pause"
    );
    h.handle_provider_response_finished(context_overflow_response(&compact))
        .expect("ignore late compact response");
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentStandaloneCompactionFailed(failed)
                    if failed.reason == tau_proto::StandaloneCompactionFailureReason::Cancelled
            ))
            .count(),
        1
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&side_cid]
            .dispatch
            .in_flight_prompt
            .is_none()
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&side_cid]
            .turn
            .turn_state,
        AgentTurnState::Idle
    ));
    h.shutdown().expect("shutdown");
}

/// Tool-backed delegate cancellation terminalizes an in-flight reactive
/// compact once, ignores its late response, and completes the parent request.
#[test]
fn reactive_context_overflow_delegate_cancel_is_terminal_once() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model")
        .supports_standalone_compaction = true;
    let call_id = ToolCallId::from("delegate-reactive-call");
    let parent = ensure_test_user_agent(&mut h);
    h.tool_routing
        .tool_runtime
        .tool_agents
        .insert(call_id.clone(), parent);
    let mut query = ext_query("q-delegate-reactive");
    query.tool_call_id = Some(call_id.clone());
    h.handle_start_agent_request(&crate::test_connection_id(HARNESS_CONNECTION_ID), query)
        .expect("start delegated agent");
    let inference = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(context_overflow_response(&inference))
        .expect("start recovery");
    let compact = read_nth_prompt_created(&h, 1);
    h.cancel_start_agent_request("q-delegate-reactive", &call_id, false)
        .expect("cancel delegate");
    h.handle_provider_response_finished(context_overflow_response(&compact))
        .expect("ignore late compact response");
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentStandaloneCompactionFailed(failed)
                    if failed.reason == tau_proto::StandaloneCompactionFailureReason::Cancelled
            ))
            .count(),
        1
    );
    assert!(ext_query_cid(&h, "q-delegate-reactive").is_none());
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::StartAgentResult(result)
            if result.query_id == "q-delegate-reactive" && result.error.is_some()
    )));
    h.shutdown().expect("shutdown");
}
