//! Observable finite-failure retry behavior through the real harness pipeline.

use super::super::lifecycle::reasoning_only_length_response;
use super::*;

mod initial_reconciliation;
mod policy_parity;

/// A real cold load restores committed debt, preserves the original model and
/// episode, and includes input committed during the backoff without replaying
/// the failed request.
#[test]
fn provider_retry_cold_crash_cut_rebuilds_reserved_successor_once() {
    check_cold_reserved_successor(false, false);
}

/// A known failed output-length attempt owns ordinary retry debt; an
/// operator can cancel it or let its exact reserved attempt run.
#[test]
fn cold_failed_output_length_successor_restores_reserved_retry() {
    for cancel in [false, true] {
        check_cold_reserved_successor(true, cancel);
    }
}

fn check_cold_reserved_successor(output_length: bool, cancel: bool) {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, source) = parked_retry_fixture_for(temp.path(), output_length);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let failed = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .clone();
    append_user_message_via_event(&mut h, "s1", "committed during retry delay");
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("crash cut")
        .to_vec();
    h.shutdown().expect("shutdown");
    super::interrupted_inference::install_agent_crash_cut(temp.path(), agent_id.as_str(), &records);
    let mut restored = super::interrupted_inference::resume_with_changed_model(temp.path());
    let cid = restored
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("loaded agent");
    assert!(
        restored
            .prompt_coordination
            .provider_admission
            .retries
            .contains_key(&cid)
    );
    assert!(
        !restored
            .provider_runtime
            .pending_prompts
            .contains_key(&source)
    );
    assert_eq!(
        event_log_count(&restored, |event| matches!(
            event,
            Event::AgentPromptCreated(_)
        )),
        0
    );
    let state = &restored.prompt_coordination.provider_admission;
    let debt = &state.retries[&cid];
    assert_eq!(debt.failed, failed);
    assert!(state.deadlines.contains(&(debt.due, cid.clone())));
    if cancel {
        assert!(restored.cancel_provider_retry(&cid, Some(&source)));
        restored.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
        assert_eq!(
            event_log_count(&restored, |event| matches!(
                event,
                Event::AgentPromptCreated(_)
            )),
            0
        );
        assert!(
            restored
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .expect("agent tree")
                .pending_inference_retry()
                .is_none()
        );
        restored.shutdown().expect("shutdown");
        return;
    }
    make_retry_due(&mut restored, &cid);
    let successor = read_nth_prompt_created(&restored, 0);
    assert_eq!(
        successor.agent_prompt_id,
        failed.retry.successor_agent_prompt_id
    );
    assert_eq!(successor.model, "test/model".into());
    assert!(
        serde_json::to_string(&successor)
            .expect("prompt")
            .contains("committed during retry delay")
    );
    let tree = restored
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("tree");
    assert_eq!(
        tree.provider_episode_id(&successor.agent_prompt_id),
        &failed.retry.episode_id
    );
    restored.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
    assert_eq!(
        event_log_count(&restored, |event| matches!(
            event,
            Event::AgentPromptCreated(_)
        )),
        1
    );
    assert!(
        !restored
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    restored.shutdown().expect("shutdown");
}

/// Rewinding outside the failed branch retires its old successor and releases
/// any prepared grant instead of retaining an impossible publication.
#[test]
fn provider_retry_branch_change_retires_unclaimed_successor() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, failed) = parked_retry_fixture(temp.path());
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.publish_event(
        None,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: agent_id.clone(),
            head: tau_proto::AgentHead::Root,
        }),
    );
    make_retry_due(&mut h, &cid);
    assert!(
        !h.prompt_coordination
            .provider_admission
            .retries
            .contains_key(&cid)
    );
    assert!(
        !h.prompt_coordination
            .provider_admission
            .pending
            .contains_key(&cid)
    );
    assert!(
        h.prompt_coordination
            .provider_admission
            .deadlines
            .is_empty()
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptCreated(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event, Event::AgentPromptTerminated(terminated) if terminated.agent_prompt_id == failed
        )),
        1
    );
    h.shutdown().expect("shutdown");
}

/// Delivers one exact provider admission stage through normal report authority.
pub(super) fn report_admission(
    h: &mut Harness,
    source: &tau_proto::ConnectionId,
    request: &tau_proto::ProviderAttemptPreparation,
    epoch: u64,
    stage: tau_proto::ProviderAttemptAdmissionStage,
) {
    h.handle_extension_event_inner(
        source,
        Event::ProviderAttemptAdmissionReported(tau_proto::ProviderAttemptAdmissionReport {
            admission_id: request.admission_id.clone(),
            provider: request.model.provider.clone(),
            profile_epoch: epoch,
            stage,
        }),
    )
    .expect("admission report");
}

/// Drives the scheduler's monotonic due boundary without sleeping.
pub(super) fn make_retry_due(h: &mut Harness, cid: &AgentId) {
    let retry = h
        .prompt_coordination
        .provider_admission
        .retries
        .get_mut(cid)
        .expect("retry");
    let previous_due = retry.due;
    retry.due = Instant::now();
    let due = retry.due;
    h.prompt_coordination
        .provider_admission
        .deadlines
        .remove(&(previous_due, cid.clone()));
    h.prompt_coordination
        .provider_admission
        .deadlines
        .insert((due, cid.clone()));
    h.process_provider_retry_deadlines(due);
}

/// Starts and fails an ordinary request using the actual report publication
/// path.
fn parked_retry_fixture(root: &std::path::Path) -> (Harness, AgentId, AgentPromptId) {
    parked_retry_fixture_for(root, false)
}

fn parked_retry_fixture_for(
    root: &std::path::Path,
    output_length: bool,
) -> (Harness, AgentId, AgentPromptId) {
    let mut h = quiet_provider_harness(root).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "retry-provider",
        "retry-provider",
        tau_proto::ClientKind::Provider,
    );
    let source = crate::test_connection_id("retry-provider");
    h.provider_runtime
        .model_routes
        .insert("test/model".into(), source.clone());
    let cid = ensure_test_user_agent(&mut h);
    append_user_message_via_event(&mut h, "s1", "original input");
    let mut prompt = h.send_prompt_to_agent("s1");
    if output_length {
        let initial = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(reasoning_only_length_response(&initial, 3))
            .expect("output-length continuation");
        prompt = read_nth_prompt_created(&h, 1).agent_prompt_id;
    }
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_extension_event_inner(
        &source,
        Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
            agent_prompt_id: prompt.clone(),
            agent_id,
            category: tau_proto::ProviderRetryCategory::Transport,
            retry_after_millis: None,
            error: Some("connection lost".to_owned()),
            usage: None,
            backend: None,
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    )
    .expect("failure");
    assert!(
        h.prompt_coordination
            .provider_admission
            .retries
            .contains_key(&cid)
    );
    (h, cid, prompt)
}

/// Canceling parked work closes its owner once and makes later timer wakes
/// inert.
#[test]
fn provider_retry_cancellation_retires_debt_without_another_attempt() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, prompt) = parked_retry_fixture(temp.path());
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    assert!(h.cancel_provider_retry(&cid, Some(&prompt)));
    assert!(!h.cancel_provider_retry(&cid, Some(&prompt)));
    h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
    assert!(
        h.prompt_coordination
            .provider_admission
            .deadlines
            .is_empty()
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptStarted(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptTerminated(_))),
        1
    );
    assert!(
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("tree")
            .pending_inference_retry()
            .is_none(),
        "retry survived cancellation: {:?}",
        h.runtime_io.publication.pending_error
    );
    h.shutdown().expect("shutdown");
}

/// Manual and timer wake paths compete for one pre-minted successor, not two.
#[test]
fn provider_retry_manual_claim_preserves_episode_and_consumes_single_successor() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, prompt) = parked_retry_fixture(temp.path());
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let failed = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .clone();
    assert!(h.retry_provider_attempt_now(&cid, Some(&prompt)));
    assert!(!h.retry_provider_attempt_now(&cid, Some(&prompt)));
    h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("tree");
    assert!(
        tree.prompt_started(&failed.retry.successor_agent_prompt_id)
            .is_some()
    );
    assert_eq!(
        tree.provider_episode_id(&failed.retry.successor_agent_prompt_id),
        &failed.retry.episode_id
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentPromptStarted(_))),
        2
    );
    h.shutdown().expect("shutdown");
}

/// Restoring process-local scheduling uses committed debt and never reuses its
/// reserved identity for unrelated work.
#[test]
fn provider_retry_restore_preserves_reserved_id_and_rebuilds_fresh_context() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, _) = parked_retry_fixture(temp.path());
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let failed = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .clone();
    let reserved_index: u64 = failed
        .retry
        .successor_agent_prompt_id
        .as_str()
        .rsplit('-')
        .next()
        .expect("suffix")
        .parse()
        .expect("index");
    assert!(h.next_prompt_index_from_log(agent_id.as_str()) > reserved_index);
    h.prompt_coordination.provider_admission = Default::default();
    assert!(h.restore_committed_provider_retry(&cid));
    let restored = &h.prompt_coordination.provider_admission.retries[&cid];
    assert_eq!(restored.failed, failed);
    assert!(restored.restore_profile);
    append_user_message_via_event(&mut h, "s1", "input after process-local restore");
    make_retry_due(&mut h, &cid);
    let prompt = read_nth_prompt_created(&h, 1);
    assert_eq!(
        prompt.agent_prompt_id,
        failed.retry.successor_agent_prompt_id
    );
    assert!(
        serde_json::to_string(&prompt)
            .expect("prompt")
            .contains("input after process-local restore")
    );
    h.shutdown().expect("shutdown");
}

/// A failed attempt releases new context without producing an assistant node,
/// and its retry materializes that context under a fresh exact prompt identity.
#[test]
fn provider_retry_rematerializes_new_context_without_failed_assistant() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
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
    let cid = ensure_test_user_agent(&mut h);
    append_user_message_via_event(&mut h, "s1", "original input");
    let prompt = h.send_prompt_to_agent("s1");
    let source = h.provider_runtime.pending_prompts[&prompt].clone();
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_extension_event_inner(
        &source,
        Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
            agent_prompt_id: prompt.clone(),
            agent_id: agent_id.clone(),
            category: tau_proto::ProviderRetryCategory::Transport,
            retry_after_millis: None,
            error: Some("connection lost".to_owned()),
            usage: None,
            backend: None,
            provider_response_id: Some("failed-response-not-an-anchor".to_owned()),
            ws_pool_delta: None,
        }),
    )
    .expect("failure observation");
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("tree");
    let failed = tree
        .pending_inference_retry()
        .unwrap_or_else(|| {
            panic!(
                "durable retry missing: failure={:?}, checkpoint={:?}, retained={}, error={:?}",
                tree.provider_attempt_failure(&prompt),
                tree.marked_inference_checkpoint(&prompt),
                h.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .contains_key(&cid),
                h.runtime_io.publication.pending_error,
            )
        })
        .clone();
    assert!(
        tree.prompt_started(&failed.retry.successor_agent_prompt_id)
            .is_none()
    );
    assert!(
        !h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    append_user_message_via_event(&mut h, "s1", "arrived during backoff");
    assert!(
        !h.provider_runtime
            .pending_prompts
            .contains_key(&failed.retry.successor_agent_prompt_id)
    );
    make_retry_due(&mut h, &cid);
    let tree = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("tree");
    assert!(
        tree.prompt_started(&failed.retry.successor_agent_prompt_id)
            .is_some()
    );
    assert!(tree.pending_inference_retry().is_none());
    assert!(
        h.provider_runtime
            .pending_prompts
            .contains_key(&failed.retry.successor_agent_prompt_id)
    );
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    let mut retry_prompt = None;
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        match entry.event {
            Event::AgentPromptCreated(created)
                if created.agent_prompt_id == failed.retry.successor_agent_prompt_id =>
            {
                retry_prompt = Some(created)
            }
            Event::ProviderResponseFinished(finished) => {
                assert_ne!(finished.agent_prompt_id, prompt)
            }
            _ => {}
        }
    }
    let retry_prompt = retry_prompt.expect("fresh materialization observed");
    assert_eq!(
        context_text_count(&retry_prompt, "arrived during backoff"),
        1
    );
    let encoded = serde_json::to_string(&retry_prompt).expect("prompt JSON");
    assert!(!encoded.contains("failed-response-not-an-anchor"));
    h.shutdown().expect("shutdown");
}

/// Standalone retries keep the transaction's original cut and identity while
/// accounting and executing each finite attempt under a distinct prompt ID.
#[test]
fn standalone_provider_retry_preserves_transaction_and_installs_one_boundary() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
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
    enable_remote_compaction_for_test_model(&mut h);
    let model = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model");
    model.supports_compaction = false;
    model.supports_standalone_compaction = true;
    model.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(900));
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(&agent_id),
    );
    let first = read_nth_prompt_created(&h, 0);
    assert_eq!(
        first.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    let original = h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .activation_dispatch
        .clone();
    h.handle_extension_event_inner(
        &crate::test_connection_id("retry-provider"),
        Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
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
    .expect("failure");
    make_retry_due(&mut h, &cid);
    let second = read_nth_prompt_created(&h, 1);
    assert_ne!(first.agent_prompt_id, second.agent_prompt_id);
    assert_eq!(
        second.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    let (old_id, old_cut, old_prompt) = match original {
        ActivationDispatchState::Running {
            id,
            cut,
            compact_prompt_id,
            ..
        } => (id, cut, compact_prompt_id),
        _ => panic!("running original transaction"),
    };
    assert!(
        matches!(&h.agent_runtime.agent_registry.agents[&cid].dispatch.activation_dispatch,
        ActivationDispatchState::Running { id, cut, compact_prompt_id, active_attempt_id, .. }
        if id == &old_id && cut == &old_cut && compact_prompt_id == &old_prompt
            && active_attempt_id == &second.agent_prompt_id)
    );
    h.handle_provider_response_finished(standalone_compaction_success_response(
        &second,
        "replacement",
    ))
    .expect("success");
    assert_eq!(
        event_log_count(&h, |event| matches!(event, Event::AgentCompacted(_))),
        1
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::ProviderStandaloneExecutionAccounted(_)
        )),
        2
    );
    h.shutdown().expect("shutdown");
}

/// Credential/capacity preparation freezes no ordinary context watermark; only
/// the exact Ready grant permits a fresh checkpoint and directed execution.
#[test]
fn provider_preparation_waits_without_context_and_executes_fresh_selected_head() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let frames = connect_ready_configured_extension(
        &mut h,
        "retry-provider",
        "retry-provider",
        tau_proto::ClientKind::Provider,
    );
    let source = crate::test_connection_id("retry-provider");
    h.extensions
        .entries
        .get_mut(&source)
        .expect("provider")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    h.provider_runtime
        .model_routes
        .insert("test/model".into(), source.clone());
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("initial".to_owned()))
        .expect("dispatch");
    let preparation = frames
        .lock()
        .expect("frames")
        .iter()
        .find_map(|frame| match peel_inner_event(&frame.frame) {
            Some(Event::AgentProviderAttemptPrepareRequested(request)) => Some(request.clone()),
            _ => None,
        })
        .expect("content-free preparation");
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::AgentInferenceDispatchStarted(_)
        )),
        0
    );
    append_user_message_via_event(&mut h, "s1", "arrived during preparation");
    h.handle_extension_event_inner(
        &source,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: preparation.model.provider.clone(),
            profile_epoch: 1,
        }),
    )
    .expect("profile");
    for stage in [
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    ] {
        h.handle_extension_event_inner(
            &source,
            Event::ProviderAttemptAdmissionReported(tau_proto::ProviderAttemptAdmissionReport {
                admission_id: preparation.admission_id.clone(),
                provider: preparation.model.provider.clone(),
                profile_epoch: 1,
                stage,
            }),
        )
        .expect("admission");
    }
    let execution = frames
        .lock()
        .expect("frames")
        .iter()
        .find_map(|frame| match peel_inner_event(&frame.frame) {
            Some(Event::AgentProviderAttemptExecuteRequested(execute)) => Some(execute.clone()),
            _ => None,
        })
        .expect("single-use finite execution");
    assert_eq!(execution.admission_id, preparation.admission_id);
    assert_eq!(
        execution.prompt.agent_prompt_id,
        preparation.agent_prompt_id
    );
    assert_eq!(
        context_text_count(&execution.prompt, "arrived during preparation"),
        1
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::AgentInferenceDispatchStarted(_)
        )),
        1
    );
    h.shutdown().expect("shutdown");
}

/// Real UI model selection must replace initial preparation without leaking a
/// slot or letting stale readiness authorize paid work or duplicate terminals.
#[test]
fn initial_model_selection_replaces_provider_preparation() {
    for prepared_before_selection in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut h = quiet_provider_harness(temp.path()).expect("harness");
        let frames = connect_ready_configured_extension(
            &mut h,
            "retry-provider",
            "retry-provider",
            tau_proto::ClientKind::Provider,
        );
        let source = crate::test_connection_id("retry-provider");
        h.extensions
            .entries
            .get_mut(&source)
            .expect("provider")
            .peer_capabilities
            .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
        let original: tau_proto::ModelId = "test/model".into();
        let alternate: tau_proto::ModelId = "test/alternate".into();
        for model in [&original, &alternate] {
            h.provider_runtime
                .model_routes
                .insert(model.clone(), source.clone());
        }
        let mut info = h.provider_runtime.model_info[&original].clone();
        info.id = alternate.clone();
        info.default_affinity = -1;
        h.provider_runtime
            .model_info
            .insert(alternate.clone(), info);
        h.provider_runtime.available_models.push(alternate.clone());
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("initial".to_owned()))
            .expect("dispatch");
        let old = h.prompt_coordination.provider_admission.pending[&cid]
            .request
            .clone();
        assert_eq!(old.model, original);
        h.handle_extension_event_inner(
            &source,
            Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
                provider: old.model.provider.clone(),
                profile_epoch: 1,
            }),
        )
        .expect("profile");
        if prepared_before_selection {
            report_admission(
                &mut h,
                &source,
                &old,
                1,
                tau_proto::ProviderAttemptAdmissionStage::Prepared,
            );
        }
        h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(old.agent_id.clone()),
                model: alternate.clone(),
            },
        )
        .expect("select alternate");
        for stage in [
            tau_proto::ProviderAttemptAdmissionStage::Prepared,
            tau_proto::ProviderAttemptAdmissionStage::Ready,
        ] {
            report_admission(&mut h, &source, &old, 1, stage);
        }
        let replacement = h.prompt_coordination.provider_admission.pending[&cid]
            .request
            .clone();
        assert_eq!(replacement.model, alternate);
        assert_ne!(replacement.admission_id, old.admission_id);
        assert_ne!(replacement.agent_prompt_id, old.agent_prompt_id);
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentInferenceDispatchStarted(_)
            )),
            0
        );
        append_user_message_via_event(&mut h, "s1", "arrived during replacement");
        for stage in [
            tau_proto::ProviderAttemptAdmissionStage::Prepared,
            tau_proto::ProviderAttemptAdmissionStage::Ready,
        ] {
            report_admission(&mut h, &source, &replacement, 1, stage);
        }
        // Old reports after execution cannot replace or release the new owner.
        for stage in [
            tau_proto::ProviderAttemptAdmissionStage::Prepared,
            tau_proto::ProviderAttemptAdmissionStage::Ready,
        ] {
            report_admission(&mut h, &source, &old, 1, stage);
        }
        let executions = frames
            .lock()
            .expect("frames")
            .iter()
            .filter_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::AgentProviderAttemptExecuteRequested(execute)) => Some(execute.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(executions.len(), 1);
        let execution = &executions[0];
        assert_eq!(execution.admission_id, replacement.admission_id);
        assert_eq!(
            execution.prompt.agent_prompt_id,
            replacement.agent_prompt_id
        );
        assert_eq!(execution.prompt.model, alternate);
        assert_eq!(
            context_text_count(&execution.prompt, "arrived during replacement"),
            1
        );
        assert_eq!(frames.lock().expect("frames").iter().filter(|frame| matches!(
            peel_inner_event(&frame.frame), Some(Event::AgentProviderAttemptReleaseRequested(release))
            if release.admission_id == old.admission_id
        )).count(), 1);
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentInferenceDispatchStarted(_)
            )),
            1
        );
        h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(old.agent_id.clone()),
                model: original.clone(),
            },
        )
        .expect("select while claimed");
        assert_eq!(
            h.prompt_coordination.provider_admission.pending[&cid].request,
            replacement
        );
        let response = standalone_compaction_success_response(&execution.prompt, "done");
        for _ in 0..2 {
            h.handle_extension_event_inner(
                &source,
                Event::ProviderResponseFinishedReported(response.clone().into()),
            )
            .expect("terminal");
        }
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::ProviderResponseFinished(_)
            )),
            1
        );
        assert_eq!(
            event_log_count(&h, |event| matches!(
                event,
                Event::AgentOuterTurnFinished(_)
            )),
            1
        );
        assert!(
            !h.prompt_coordination
                .provider_admission
                .pending
                .contains_key(&cid)
        );
        assert!(
            !h.prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(&cid)
        );
        h.shutdown().expect("shutdown");
    }
}

/// A failure blocks already-queued first attempts too. Replacing the private
/// profile releases only its old shared evidence, with no payload held in wait.
#[test]
fn shared_cooldown_parks_queued_first_attempt_and_profile_rotation_releases_it() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let frames = connect_ready_configured_extension(
        &mut h,
        "retry-provider",
        "retry-provider",
        tau_proto::ClientKind::Provider,
    );
    let source = crate::test_connection_id("retry-provider");
    h.extensions
        .entries
        .get_mut(&source)
        .expect("provider")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    h.provider_runtime
        .model_routes
        .insert("test/model".into(), source.clone());
    let first_cid = ensure_test_user_agent(&mut h);
    let second_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    h.handle_extension_event_inner(
        &source,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: tau_proto::ProviderName::new("test"),
            profile_epoch: 1,
        }),
    )
    .expect("profile");
    for cid in [&first_cid, &second_cid] {
        h.dispatch_prompt_for_agent(cid, PendingPrompt::user("work".to_owned()))
            .expect("dispatch");
    }
    let first = h.prompt_coordination.provider_admission.pending[&first_cid]
        .request
        .clone();
    let second = h.prompt_coordination.provider_admission.pending[&second_cid]
        .request
        .clone();
    report_admission(
        &mut h,
        &source,
        &first,
        1,
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
    );
    report_admission(
        &mut h,
        &source,
        &first,
        1,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    report_admission(
        &mut h,
        &source,
        &second,
        1,
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
    );
    h.handle_extension_event_inner(
        &source,
        Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
            agent_prompt_id: first.agent_prompt_id.clone(),
            agent_id: first.agent_id.clone(),
            category: tau_proto::ProviderRetryCategory::Throttle,
            retry_after_millis: Some(60_000),
            error: None,
            usage: None,
            backend: None,
            provider_response_id: None,
            ws_pool_delta: None,
        }),
    )
    .expect("failure");
    report_admission(
        &mut h,
        &source,
        &second,
        1,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    assert!(
        !h.provider_runtime
            .pending_prompts
            .contains_key(&second.agent_prompt_id)
    );
    assert!(frames.lock().expect("frames").iter().any(|frame| matches!(
        peel_inner_event(&frame.frame), Some(Event::AgentProviderAttemptReleaseRequested(release))
        if release.admission_id == second.admission_id
    )));
    h.handle_extension_event_inner(
        &source,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: tau_proto::ProviderName::new("test"),
            profile_epoch: 2,
        }),
    )
    .expect("new profile");
    let release_due = h.prompt_coordination.provider_admission.pending[&second_cid]
        .parked_until
        .expect("release jitter");
    h.process_provider_retry_deadlines(release_due);
    let refreshed = h.prompt_coordination.provider_admission.pending[&second_cid]
        .request
        .clone();
    assert_ne!(second.admission_id, refreshed.admission_id);
    assert_eq!(second.agent_prompt_id, refreshed.agent_prompt_id);
    report_admission(
        &mut h,
        &source,
        &refreshed,
        2,
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
    );
    report_admission(
        &mut h,
        &source,
        &refreshed,
        2,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    assert!(
        h.provider_runtime
            .pending_prompts
            .contains_key(&second.agent_prompt_id)
    );
    assert!(
        !h.provider_runtime
            .pending_prompts
            .contains_key(&first.agent_prompt_id)
    );
    h.shutdown().expect("shutdown");
}
