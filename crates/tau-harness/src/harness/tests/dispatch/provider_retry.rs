//! Observable finite-failure retry behavior through the real harness pipeline.

use super::super::lifecycle::reasoning_only_length_response;
use super::*;

mod branch_navigation;
mod checkpoint_capacity;
mod initial_reconciliation;
mod policy_parity;
mod supersession;
mod targeted;

/// A real cold load restores committed debt, preserves the original model and
/// episode, and includes input committed during the backoff without replaying
/// the failed request.
#[test]
fn provider_retry_cold_crash_cut_rebuilds_reserved_successor_once() {
    check_cold_reserved_successor(FailureSite::Initial, false);
}

/// A known failed output-length attempt owns ordinary retry debt; an
/// operator can cancel it or let its exact reserved attempt run.
#[test]
fn cold_failed_output_length_successor_restores_reserved_retry() {
    for cancel in [false, true] {
        check_cold_reserved_successor(FailureSite::OutputLength, cancel);
    }
}

/// A closed post-compaction checkpoint must not shadow its retry or a
/// settled turn on restart.
#[test]
fn cold_failed_post_compaction_checkpoint_releases_recovery() {
    for cancel in [false, true] {
        check_cold_reserved_successor(FailureSite::PostCompaction, cancel);
    }
}

/// An ordinary post-compaction retry still uses ordinary interruption policy:
/// only the unknown retry gets an interrupted terminal and one fresh dispatch.
#[test]
fn cold_unknown_ordinary_post_compaction_retry_owns_its_checkpoint() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, source) = parked_retry_fixture_for(temp.path(), FailureSite::PostCompaction);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let retry = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .retry
        .successor_agent_prompt_id
        .clone();
    make_retry_due(&mut h, &cid);
    let tree = h
        .session_runtime
        .agent_store
        .agent(id.as_str())
        .expect("tree");
    assert!(tree.preceding_compaction_grew(&retry));
    assert!(!tree.preceding_compaction_grew(&read_nth_prompt_created(&h, 0).agent_prompt_id));
    let mut restored = crash_and_restart(h, temp.path(), &id);
    assert_eq!(
        event_log_count(
            &restored,
            |e| matches!(e, Event::ProviderResponseFinished(r) if r.interrupted_retry && r.agent_prompt_id == retry)
        ),
        1
    );
    assert_eq!(
        event_log_count(&restored, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    let fresh = read_nth_prompt_created(&restored, 0);
    assert_ne!(fresh.agent_prompt_id, source);
    assert_ne!(fresh.agent_prompt_id, retry);
    // Restart deliberately changed the selected model. Restore eligibility
    // so only the growth guard can prevent another reactive compaction.
    restored
        .agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some("test/model".into());
    restored
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supports_standalone_compaction = true;
    restored
        .handle_provider_response_finished(context_overflow_response(&fresh))
        .expect("renewed capacity rejection");
    assert_eq!(
        event_log_count(&restored, |e| matches!(e,
            Event::ProviderResponseFinished(r) if r.agent_prompt_id == fresh.agent_prompt_id
                && r.recovery_disposition == tau_proto::ContextRecoveryDisposition::CompactionGrowthStopped
        )),
        1
    );
    let records = restored
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("journal");
    let cold = tau_core::AgentTree::from_events(id, &records);
    assert!(cold.preceding_compaction_grew(&fresh.agent_prompt_id));
    restored.shutdown().expect("shutdown");
}

#[derive(Clone, Copy)]
enum FailureSite {
    Initial,
    OutputLength,
    PostCompaction,
}

fn check_cold_reserved_successor(site: FailureSite, cancel: bool) {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, source) = parked_retry_fixture_for(temp.path(), site);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let failed = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .clone();
    let turn = h
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("agent tree")
        .prompt_started(&source)
        .expect("failed attempt")
        .outer_turn_id
        .clone()
        .expect("original turn");
    if !cancel {
        append_user_message_via_event(&mut h, "s1", "committed during retry delay");
    }
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("crash cut")
        .to_vec();
    h.shutdown().expect("shutdown");
    super::interrupted_inference::install_agent_crash_cut(temp.path(), agent_id.as_str(), &records);
    let mut restored = super::interrupted_inference::resume_with_changed_model(temp.path());
    let observer = PromptStartObserver::connect(&mut restored);
    if matches!(site, FailureSite::PostCompaction) {
        assert!(
            restored
                .session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .expect("agent tree")
                .standalone_compaction_recovery()
                .is_none(),
            "closed checkpoint still owns recovery"
        );
    }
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
    assert_eq!(failed.dispatch_to_first_semantic_us, Some(1234));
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
                .is_none(),
            "cancel errors: {:?}",
            restored.runtime_io.publication.pending_error
        );
        if matches!(site, FailureSite::PostCompaction) {
            assert_exact_post_compaction_cancellation(&restored, &agent_id, &source);
        }
        assert_settled_on_restart(restored, temp.path(), &agent_id, &turn);
        return;
    }
    make_retry_due(&mut restored, &cid);
    let successor = read_nth_prompt_created(&restored, 0);
    observer.assert_start(&successor.agent_prompt_id, false);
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
    if !matches!(site, FailureSite::Initial) {
        restored
            .handle_provider_response_finished(provider_text_response(
                &successor.agent_prompt_id,
                agent_id.clone(),
                "done",
            ))
            .expect("success");
        if matches!(site, FailureSite::OutputLength) {
            assert_eq!(
                event_log_count(
                    &restored,
                    |e| matches!(e, Event::ProviderResponseFinished(r) if r.agent_prompt_id == successor.agent_prompt_id && matches!(r.output_length_disposition, tau_proto::OutputLengthDisposition::ContinuationTerminal { .. }))
                ),
                1,
                "restored retry settles its original output-length owner"
            );
        }
        assert_settled_on_restart(restored, temp.path(), &agent_id, &turn);
    } else {
        restored.shutdown().expect("shutdown");
    }
}

/// A canonical retry cancellation is the narrow exception to the marked-owner
/// rule: an unmarked checkpoint alone, stale reason or unrelated parent cannot
/// close it.
fn assert_exact_post_compaction_cancellation(
    h: &Harness,
    agent_id: &tau_proto::AgentId,
    source: &AgentPromptId,
) {
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent journal");
    let at = records
        .iter()
        .position(
            |r| matches!(&r.event, Event::AgentPromptTerminated(t) if &t.agent_prompt_id == source),
        )
        .expect("durable cancellation");
    let mut prefix = records[..=at].to_vec();
    prefix[at].parent = tau_core::AgentEventParent::Root;
    assert!(tau_core::AgentTree::try_from_events(agent_id.clone(), &prefix).is_err());
    prefix[at] = records[at].clone();
    let Event::AgentPromptTerminated(cancel) = &mut prefix[at].event else {
        unreachable!()
    };
    cancel.reason = tau_proto::AgentPromptTerminationReason::Stale;
    assert!(tau_core::AgentTree::try_from_events(agent_id.clone(), &prefix).is_err());
}

fn crash_and_restart(mut h: Harness, path: &Path, agent_id: &tau_proto::AgentId) -> Harness {
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent journal")
        .to_vec();
    h.shutdown().expect("shutdown");
    super::interrupted_inference::install_agent_crash_cut(path, agent_id.as_str(), &records);
    super::interrupted_inference::resume_with_changed_model(path)
}

fn assert_settled_on_restart(
    h: Harness,
    path: &Path,
    agent_id: &tau_proto::AgentId,
    turn: &tau_proto::AgentOuterTurnId,
) {
    let mut restored = crash_and_restart(h, path, agent_id);
    let tree = restored
        .session_runtime
        .agent_store
        .agent(agent_id.as_str())
        .expect("agent tree");
    let records = restored
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("agent journal");
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(&r.event, Event::AgentOuterTurnStarted(_)))
            .count(),
        1,
        "cold retry cannot start a new turn"
    );
    assert_eq!(
        records
            .iter()
            .filter(
                |r| matches!(&r.event, Event::AgentOuterTurnFinished(f) if &f.outer_turn_id == turn)
            )
            .count(),
        1,
        "original turn closes once"
    );
    assert!(!tree.outer_turn_is_open(turn));
    assert!(tree.standalone_compaction_recovery().is_none());
    assert!(tree.pending_inference_retry().is_none());
    assert_eq!(
        event_log_count(&restored, |event| matches!(
            event,
            Event::AgentPromptCreated(_)
        )),
        0
    );
    restored.shutdown().expect("shutdown");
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
pub(in crate::harness::tests) fn make_retry_due(h: &mut Harness, cid: &AgentId) {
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
    parked_retry_fixture_for(root, FailureSite::Initial)
}

fn parked_retry_fixture_for(
    root: &std::path::Path,
    site: FailureSite,
) -> (Harness, AgentId, AgentPromptId) {
    let (mut h, cid, prompt) = active_attempt_fixture(root, site);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    fail_transport(&mut h, agent_id, &prompt);
    assert!(
        h.prompt_coordination
            .provider_admission
            .retries
            .contains_key(&cid)
    );
    (h, cid, prompt)
}

fn active_attempt_fixture(
    root: &std::path::Path,
    site: FailureSite,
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
    if matches!(site, FailureSite::PostCompaction) {
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model")
            .supports_standalone_compaction = true;
    }
    let mut prompt = h.send_prompt_to_agent("s1");
    if matches!(site, FailureSite::OutputLength) {
        let initial = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(reasoning_only_length_response(&initial, 3))
            .expect("output-length continuation");
        prompt = read_nth_prompt_created(&h, 1).agent_prompt_id;
    } else if matches!(site, FailureSite::PostCompaction) {
        let observer = PromptStartObserver::connect(&mut h);
        let initial = read_nth_prompt_created(&h, 0);
        h.handle_provider_response_finished(context_overflow_response(&initial))
            .expect("reactive rejection");
        let compact = read_nth_prompt_created(&h, 1);
        let mut summary =
            provider_text_response(&compact.agent_prompt_id, compact.agent_id, "summary");
        summary.compaction_input_bytes = Some(tau_proto::CompactionInputBytes {
            before: 100,
            after: 101,
        });
        h.handle_provider_response_finished(summary)
            .expect("compact replacement");
        prompt = read_nth_prompt_created(&h, 2).agent_prompt_id;
        observer.assert_start(&prompt, true);
    }
    (h, cid, prompt)
}

/// Fail the exact live provider attempt, preserving normal report admission.
pub(in crate::harness::tests) fn fail_transport(
    h: &mut Harness,
    agent_id: tau_proto::AgentId,
    prompt: &AgentPromptId,
) {
    let provider = h.provider_runtime.pending_prompts[prompt].clone();
    h.handle_extension_event_inner(
        &provider,
        Event::ProviderAttemptFailedReported(tau_proto::ProviderAttemptFailedReport {
            incomplete_thinking: false,
            dispatch_to_first_semantic_us: Some(1234),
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
}

/// A UI intent queued in backoff survives multiple fresh prompt IDs but
/// still claims just one closed boundary, including after cancellation.
#[test]
fn queued_ui_compaction_follows_provider_retry_episode() {
    for cancel in [false, true] {
        let temp = TempDir::new().expect("temp");
        let (mut h, cid, original) = parked_retry_fixture(temp.path());
        let id = durable_agent_id_for_conversation(&h, &cid);
        enable_remote_compaction_for_test_model(&mut h);
        h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model")
            .supports_standalone_compaction = true;
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(id.as_str()),
        );
        assert!(h.retry_provider_attempt_now(&cid, Some(&original)));
        let second = read_nth_prompt_created(&h, 1).agent_prompt_id;
        fail_transport(&mut h, id.clone(), &second);
        make_retry_due(&mut h, &cid);
        let last = read_nth_prompt_created(&h, 2).agent_prompt_id;
        assert_eq!(
            event_log_count(&h, |e| matches!(
                e,
                Event::AgentStandaloneCompactionStarted(_)
            )),
            0
        );
        if cancel {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: h.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(id.clone()),
                    agent_prompt_id: Some(last.clone()),
                },
            );
            assert_eq!(
                event_log_count(&h, |e| matches!(
                    e,
                    Event::AgentStandaloneCompactionStarted(_)
                )),
                1
            );
            let before = event_log_count(&h, |e| matches!(e, Event::ProviderResponseFinished(_)));
            h.handle_provider_response_finished(provider_text_response(&last, id.clone(), "late"))
                .expect("ignore late response");
            assert_eq!(
                event_log_count(&h, |e| matches!(e, Event::ProviderResponseFinished(_))),
                before
            );
        } else {
            h.handle_provider_response_finished(provider_text_response(&last, id.clone(), "done"))
                .expect("finish");
        }
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("journal");
        let replay =
            tau_core::AgentTree::try_from_events(id.clone(), &records).expect("cold replay");
        assert_eq!(replay.provider_episode_id(&last), &original);
        assert_eq!(records.iter().filter(|r| matches!(&r.event,
            Event::AgentStandaloneCompactionStarted(start) if matches!(start.trigger, tau_proto::StandaloneCompactionTrigger::ManualUi { .. })
        )).count(), 1);
        h.shutdown().expect("shutdown");
    }
}

/// A length continuation starts a different provider episode even though
/// it retains the outer turn, model, and branch.
#[test]
fn ui_compaction_generation_pin_excludes_previous_episode() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, _) = parked_retry_fixture_for(temp.path(), FailureSite::OutputLength);
    let tree = agent_tree_for_conversation(&h, &cid);
    let first = tau_proto::MaterializedPromptGeneration::from_inference_generation(1);
    assert!(!tree.matches_ui_compaction_generation(first));
    h.shutdown().expect("shutdown");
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
    let observer = PromptStartObserver::connect(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let failed = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .clone();
    assert!(h.retry_provider_attempt_now(&cid, Some(&prompt)));
    assert!(!h.retry_provider_attempt_now(&cid, Some(&prompt)));
    observer.assert_start(&failed.retry.successor_agent_prompt_id, true);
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

#[test]
fn provider_retry_terminal_uses_episode_failures() {
    for (attempt, error) in [(2, false), (3, false), (2, true)] {
        let temp = TempDir::new().expect("temp");
        let (mut h, cid, _) = parked_retry_fixture(temp.path());
        let id = durable_agent_id_for_conversation(&h, &cid);
        make_retry_due(&mut h, &cid);
        if attempt == 3 {
            let second = read_nth_prompt_created(&h, 1);
            fail_transport(&mut h, id.clone(), &second.agent_prompt_id);
            make_retry_due(&mut h, &cid);
        }
        let prompt = read_nth_prompt_created(&h, attempt - 1).agent_prompt_id;
        let mut terminal =
            provider_text_response(&prompt, id.clone(), if error { "" } else { "ok" });
        if error {
            terminal.stop_reason = tau_proto::ProviderStopReason::Error;
            terminal.error = Some("rejected".into());
            terminal.failure_kind = Some(tau_proto::ProviderFailureKind::RequestRejected);
        }
        h.handle_provider_response_finished(terminal)
            .expect("terminal");
        assert_eq!(
            event_log_count(&h, |event| matches!(event,
                Event::ProviderResponseFinished(response) if response.agent_prompt_id == prompt
                    && response.provider_attempt.get() as usize == attempt
            )),
            1
        );
        if error {
            assert!(matches!(
                h.agent_runtime.agent_watch.provider_status[id.as_str()].state,
                tau_proto::AgentWatchProviderState::TerminalError { attempt: 2, .. }
            ));
        }
        h.shutdown().expect("shutdown");
    }
}

/// A failed attempt releases new context without producing an assistant node,
/// and its retry materializes that context under a fresh exact prompt identity.
#[test]
fn provider_retry_rematerializes_new_context_without_failed_assistant() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    h.config
        .accepted_harness_settings
        .agent_timing
        .min_turn_time = Duration::from_secs(1);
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
            incomplete_thinking: false,
            dispatch_to_first_semantic_us: None,
            agent_prompt_id: prompt.clone(),
            agent_id: agent_id.clone(),
            category: tau_proto::ProviderRetryCategory::Transport,
            retry_after_millis: None,
            error: Some("connection lost".to_owned()),
            usage: Some(tau_proto::ProviderTokenUsage {
                prompt_sent_tokens: 10,
                prompt_cached_tokens: 2,
                prompt_cache_read_ceiling_tokens: Some(9),
                cache: Some(Box::new(tau_proto::ProviderCacheUsage {
                    read_tokens: Some(17),
                    write_tokens: Some(4),
                    ..Default::default()
                })),
                ..Default::default()
            }),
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
    let usage = failed.usage.as_ref().expect("known failed usage");
    assert_eq!(usage.prompt_cached_tokens, 10);
    assert_eq!(usage.prompt_cache_read_ceiling_tokens, None);
    let cache = usage.cache.as_ref().expect("nested cache");
    assert_eq!(cache.read_tokens, Some(10));
    assert_eq!(cache.write_tokens, Some(0));
    assert_eq!(
        h.session_runtime
            .current_session_state
            .token_usage
            .total
            .cached_tokens,
        10
    );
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
    assert!(
        !h.provider_runtime
            .pending_prompts
            .contains_key(&failed.retry.successor_agent_prompt_id)
    );
    make_retry_due(&mut h, &cid);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    append_user_message_via_event(&mut h, "s1", "arrived during backoff");
    let deadline = h.next_turn_floor().expect("failure starts pacing");
    drive_turn_floor(&mut h, deadline);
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
            incomplete_thinking: false,
            dispatch_to_first_semantic_us: Some(12),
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
    assert_eq!(
        h.prompt_coordination.provider_admission.retries[&cid]
            .failed
            .dispatch_to_first_semantic_us,
        None
    );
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
    targeted_cancel::reject(
        &mut h,
        &cid,
        test_agent_prompt_id("previous"),
        "no active turn to cancel",
    );
    assert!(!frames.lock().expect("frames").iter().any(|frame| matches!(
        peel_inner_event(&frame.frame),
        Some(Event::AgentProviderAttemptReleaseRequested(_))
    )));
    h.handle_extension_event_inner(
        &source,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: preparation.model.provider.clone(),
            profile_epoch: 1,
        }),
    )
    .expect("profile");
    use tau_proto::ProviderAttemptAdmissionStage::{Prepared, Ready};
    report_admission(&mut h, &source, &preparation, 1, Prepared);
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::AgentInferenceDispatchStarted(_)
                | Event::AgentPromptStarted(_)
                | Event::AgentPromptCreated(_)
        )),
        0
    );
    assert!(!frames.lock().expect("frames").iter().any(|frame| matches!(
        peel_inner_event(&frame.frame),
        Some(Event::AgentProviderAttemptExecuteRequested(_))
    )));
    append_user_message_via_event(&mut h, "s1", "arrived during preparation");
    report_admission(&mut h, &source, &preparation, 1, Ready);
    report_admission(&mut h, &source, &preparation, 1, Ready);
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
            incomplete_thinking: false,
            dispatch_to_first_semantic_us: None,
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

/// Backoff and rejection leave Working intact; only settlement notifies a
/// watcher.
#[test]
fn cancellation_settles_working_once_with_or_without_retry() {
    use tau_proto::AgentWorkStatusPhase::*;
    for retry in [false, true] {
        for phase in [Working, Waiting, Done, Blocked] {
            let temp = TempDir::new().expect("temp");
            let mut h = quiet_provider_harness(temp.path()).expect("harness");
            let cid = ensure_test_user_agent(&mut h);
            h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("cancel me".into()))
                .expect("dispatch");
            let created = read_nth_prompt_created(&h, 0);
            let prompt = &created.agent_prompt_id;
            let id = &created.agent_id;
            watch_working(&mut h, &cid);
            if phase != Working {
                h.report_agent_work_status(
                    &cid,
                    crate::WorkStatusReport::new(phase, "prior phase".to_owned())
                        .expect("valid report"),
                )
                .expect("status");
            }
            if retry {
                fail_transport(&mut h, id.clone(), prompt);
                assert!(
                    h.prompt_coordination
                        .provider_admission
                        .retries
                        .contains_key(&cid)
                );
                h.session_runtime
                    .persistence_owner
                    .as_ref()
                    .expect("owner")
                    .reject_admissions_after_for_test(0, 1);
            }
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: h.session_runtime.current_session_id.clone(),
                    target_agent_id: Some(id.clone()),
                    agent_prompt_id: Some(prompt.clone()),
                },
            );
            if retry {
                assert_eq!(
                    h.agent_runtime.agent_registry.agents[&cid]
                        .turn
                        .work_status
                        .phase(),
                    phase
                );
                h.retry_pending_agent_publications();
            }
            h.handle_provider_response_finished(provider_text_response(prompt, id.clone(), "late"))
                .expect("late");
            if phase == Working {
                let records = h
                    .session_runtime
                    .agent_store
                    .snapshot_agent_events_for_test(id.as_str())
                    .expect("records");
                assert_eq!(records.iter().filter(|r| matches!(&r.event, Event::AgentPromptTerminated(term) if term.agent_prompt_id == *prompt)).count(), 1);
                let cold = tau_core::AgentTree::from_events(id.clone(), &records);
                assert!(cold.pending_inference_retry().is_none());
                assert_cancelled_status(&h, &cid);
            } else {
                assert_eq!(
                    h.agent_runtime.agent_registry.agents[&cid]
                        .turn
                        .work_status
                        .phase(),
                    phase
                );
            }
            h.shutdown().expect("shutdown");
        }
    }
}

/// Abandonment after rewinding over a released steer is not Escape on the
/// selected turn.
#[test]
fn cancellation_settles_working_only_on_selected_retry_tail() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("work".into()))
        .expect("dispatch");
    let created = read_nth_prompt_created(&h, 0);
    watch_working(&mut h, &cid);
    let through = h.selected_head_for_agent(&cid).expect("checkpoint");
    h.publish_prompts_as_steered(&cid, vec![PendingPrompt::user("deferred".to_owned())], None);
    assert_eq!(h.selected_head_for_agent(&cid), Some(through));
    fail_transport(&mut h, created.agent_id.clone(), &created.agent_prompt_id);
    assert_ne!(h.selected_head_for_agent(&cid), Some(through));
    h.publish_event(
        None,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: created.agent_id,
            head: through,
        }),
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptTerminated(term) if term.agent_prompt_id == created.agent_prompt_id)
        ),
        1
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Working
    );
    h.shutdown().expect("shutdown");
}

/// Escape during canonical failure publication must follow the attempt into
/// backoff.
#[test]
fn cancellation_settles_working_across_parked_failure() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("work".into()))
        .expect("dispatch");
    let created = read_nth_prompt_created(&h, 0);
    watch_working(&mut h, &cid);
    connect_test_tool(&mut h, "failure-interceptor");
    h.handle_extension_event(
        "failure-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_ATTEMPT_FAILED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    fail_transport(&mut h, created.agent_id.clone(), &created.agent_prompt_id);
    targeted_cancel::reject_stale(&mut h, &cid, test_agent_prompt_id("previous"));
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(created.agent_id),
            agent_prompt_id: Some(created.agent_prompt_id.clone()),
        },
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .work_status
            .phase(),
        tau_proto::AgentWorkStatusPhase::Working
    );
    h.handle_extension_event(
        "failure-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass");
    h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
        1
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptTerminated(term) if term.agent_prompt_id == created.agent_prompt_id)
        ),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::UiCancelPrompt(_))),
        1
    );
    assert_cancelled_status(&h, &cid);
    h.shutdown().expect("shutdown");
}

#[test]
fn standalone_route_loss_during_backoff_retires_retry() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    enable_remote_compaction_for_test_model(&mut h);
    let key = "test/model".into();
    let model = h.provider_runtime.model_info.get_mut(&key).expect("model");
    model.supports_compaction = false;
    model.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    let compact = |h: &mut Harness| {
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(&id),
        )
    };
    compact(&mut h);
    let first = read_nth_prompt_created(&h, 0);
    fail_transport(&mut h, id.clone(), &first.agent_prompt_id);
    let stale = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .retry
        .successor_agent_prompt_id
        .clone();
    let source = h.provider_runtime.model_routes.remove(&key).expect("route");
    make_retry_due(&mut h, &cid);
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentStandaloneCompactionFailed(f) if f.reason == tau_proto::StandaloneCompactionFailureReason::RouteFailed)
        ),
        1
    );
    assert!(!h.retry_provider_attempt_now(&cid, Some(&stale)));
    assert!(h.next_provider_retry_deadline().is_none());
    assert!(
        !h.agent_runtime
            .agent_watch
            .provider_status
            .get(id.as_str())
            .is_some_and(|status| matches!(
                status.state,
                tau_proto::AgentWatchProviderState::Retrying { .. }
            ))
    );
    h.extensions
        .entries
        .get_mut(&source)
        .expect("provider")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    h.provider_runtime.model_routes.insert(key, source);
    compact(&mut h);
    let second = &h.prompt_coordination.provider_admission.pending[&cid].request;
    assert_eq!(second.episode_id, second.agent_prompt_id);
    assert_eq!(second.attempt, tau_proto::ProviderAttempt::ONE);
    assert_ne!(second.agent_prompt_id, stale);
    assert_eq!(
        second.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    h.shutdown().expect("shutdown");
}

/// A standalone retry settles through the transaction instead of prompt
/// termination.
#[test]
fn cancellation_settles_working_after_standalone_backoff() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    enable_remote_compaction_for_test_model(&mut h);
    let model = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model");
    model.supports_compaction = false;
    model.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(&id),
    );
    let created = read_nth_prompt_created(&h, 0);
    watch_working(&mut h, &cid);
    fail_transport(&mut h, id, &created.agent_prompt_id);
    assert!(h.cancel_provider_retry(&cid, Some(&created.agent_prompt_id)));
    assert_cancelled_status(&h, &cid);
    h.shutdown().expect("shutdown");
}

/// A crash on either side of the finish cannot resurrect the output-length
/// plan. The attempt failed; cancellation retires debt without another
/// response.
#[test]
fn output_length_retry_cancellation_cuts_never_redispatch() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, prompt) = parked_retry_fixture_for(temp.path(), FailureSite::OutputLength);
    let id = durable_agent_id_for_conversation(&h, &cid);
    assert!(h.cancel_provider_retry(&cid, Some(&prompt)));
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("records")
        .to_vec();
    let at = records.iter().position(|r| {
        matches!(&r.event, Event::AgentPromptTerminated(term) if term.agent_prompt_id == prompt)
    }).expect("cancellation");
    assert!(!records.iter().any(|r| {
        matches!(&r.event, Event::ProviderResponseFinished(response) if response.agent_prompt_id == prompt)
    }));
    let finish = records
        .iter()
        .position(|r| matches!(&r.event, Event::AgentOuterTurnFinished(_)))
        .expect("finish");
    assert!(finish > at);
    h.shutdown().expect("shutdown");
    for last in [at, finish] {
        super::interrupted_inference::install_agent_crash_cut(
            temp.path(),
            id.as_str(),
            &records[..=last],
        );
        let mut restored = super::interrupted_inference::resume_with_changed_model(temp.path());
        restored.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
        let tree = restored
            .session_runtime
            .agent_store
            .agent(id.as_str())
            .expect("tree");
        assert!(tree.pending_inference_retry().is_none());
        assert!(tree.output_length_continuation_recovery().is_none());
        // No decision or explicit finish-owed bit authorizes a synthetic
        // finish.
        let turn = tree
            .prompt_started(&prompt)
            .expect("start")
            .outer_turn_id
            .as_ref()
            .expect("turn");
        assert_eq!(tree.outer_turn_is_open(turn), last == at);
        assert_eq!(
            event_log_count(&restored, |e| matches!(
                e,
                Event::AgentPromptCreated(_) | Event::ProviderResponseFinished(_)
            )),
            0
        );
        restored.shutdown().expect("shutdown");
    }
}
