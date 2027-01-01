//! Admission-aware counterparts to the legacy retry and publication cut
//! oracles.

use super::super::super::{interrupted_inference, provider_responses};
use super::terminal_continuations::preparations;
use super::*;

/// The failed attempt and terminal each own exactly one usage snapshot,
/// even when the scheduler restarts between the two generations.
#[test]
fn incomplete_thinking_stops_after_one_immediate_retry() {
    for restart in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let mut cid = f.ordinary();
        let first = f.request(&cid);
        f.admit(&first);
        incomplete_thinking(&mut f, &first, 12_716);
        let plan = &f.h.prompt_coordination.provider_admission.retries[&cid]
            .failed
            .retry;
        assert!(plan.incomplete_thinking);
        assert_eq!(plan.delay_millis, 0);
        assert!(!f.cooling());
        if restart {
            let records = snapshot(&f, &first.agent_id);
            f.h.shutdown().expect("shutdown");
            interrupted_inference::install_agent_crash_cut(
                temp.path(),
                first.agent_id.as_str(),
                &records,
            );
            f = resume_provider(temp.path(), false);
            cid =
                f.h.runtime_agent_id_for_target_agent(Some(first.agent_id.as_str()))
                    .expect("agent");
        }
        f.h.process_provider_retry_deadlines(Instant::now());
        let second = f.request(&cid);
        assert_eq!(second.attempt.get(), 2);
        f.admit(&second);
        incomplete_thinking(&mut f, &second, 12_196);
        f.h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
        assert_settled(&f, &cid, &first.agent_id, &[&second.agent_prompt_id]);
        assert!(
            !f.h.prompt_coordination
                .provider_admission
                .retries
                .contains_key(&cid)
        );
        // Running totals start anew on resume; durable usage spans both runs.
        let live = &f.h.session_runtime.current_session_state.token_usage.total;
        assert_eq!(live.received_tokens, if restart { 12_196 } else { 24_912 });
        let records = snapshot(&f, &first.agent_id);
        let counts = records
            .iter()
            .filter_map(|r| match &r.event {
                Event::ProviderAttemptFailed(failed) => failed.usage.as_ref(),
                Event::ProviderResponseFinished(response) => {
                    assert_eq!(response.stop_reason, tau_proto::ProviderStopReason::Error);
                    assert!(
                        response
                            .error
                            .as_deref()
                            .is_some_and(|e| e.contains("incomplete_thinking"))
                    );
                    assert!(response.output_items.is_empty());
                    response.usage.as_ref()
                }
                _ => None,
            })
            .map(|usage| usage.response_received_tokens)
            .collect::<Vec<_>>();
        assert_eq!(counts, [12_716, 12_196]);
        f.h.shutdown().expect("shutdown");
    }
}

/// Standalone accounting owns both pre-output attempts, without another
/// budget of three retries or a second charge for the failure fact.
#[test]
fn incomplete_thinking_stops_pre_output_compaction() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let cid = f.compact();
    for tokens in [7, 10] {
        let request = f.request(&cid);
        f.admit(&request);
        incomplete_thinking(&mut f, &request, tokens);
        f.h.process_provider_retry_deadlines(Instant::now());
    }
    assert!(
        !f.h.prompt_coordination
            .provider_admission
            .retries
            .contains_key(&cid)
    );
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::AgentStandaloneCompactionFailed(failed)
                if failed.description().contains("incomplete_thinking")
        )),
        1
    );
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::ProviderStandaloneExecutionAccounted(_)
        )),
        2
    );
    assert_eq!(
        f.h.session_runtime
            .current_session_state
            .token_usage
            .total
            .received_tokens,
        17
    );
    f.h.shutdown().expect("shutdown");
}

/// An intervening infrastructure failure breaks the generation failure streak.
#[test]
fn incomplete_thinking_allows_recovery_after_intervening_overload() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let cid = f.ordinary();
    let first = f.request(&cid);
    f.admit(&first);
    incomplete_thinking(&mut f, &first, 7);
    f.h.process_provider_retry_deadlines(Instant::now());
    let second = f.request(&cid);
    f.admit(&second);
    f.fail(&second, tau_proto::ProviderRetryCategory::Overload, None);
    assert!(f.deadline(&cid) > Instant::now());
    make_retry_due(&mut f.h, &cid);
    let third = f.request(&cid);
    f.admit(&third);
    incomplete_thinking(&mut f, &third, 10);
    f.h.process_provider_retry_deadlines(Instant::now());
    let fourth = f.request(&cid);
    f.admit(&fourth);
    f.succeed(&cid);
    assert_settled(&f, &cid, &first.agent_id, &[&fourth.agent_prompt_id]);
    f.h.shutdown().expect("shutdown");
}

fn incomplete_thinking(
    f: &mut PolicyHarness,
    request: &tau_proto::ProviderAttemptPreparation,
    tokens: u64,
) {
    let report = tau_proto::ProviderAttemptFailedReport {
        incomplete_thinking: true,
        dispatch_to_first_semantic_us: None,
        agent_prompt_id: request.agent_prompt_id.clone(),
        agent_id: request.agent_id.clone(),
        category: tau_proto::ProviderRetryCategory::Unknown,
        retry_after_millis: None,
        error: None,
        usage: Some(tau_proto::ProviderTokenUsage {
            response_received_tokens: tokens,
            ..Default::default()
        }),
        backend: None,
        provider_response_id: None,
        ws_pool_delta: None,
    };
    f.h.handle_extension_event_inner(&f.source, Event::ProviderAttemptFailedReported(report))
        .expect("failure");
}

/// Cold retry debt must reserve its durable successor on a new connection and
/// profile, not inherit the failed process's consumed grant or current UI
/// model.
#[test]
fn cold_retry_requires_fresh_admission_for_reserved_successor() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let cid = f.ordinary();
    let first = f.request(&cid);
    f.admit(&first);
    f.fail(&first, tau_proto::ProviderRetryCategory::Transport, None);
    let failed = f.h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .clone();
    append_user_message_via_event(&mut f.h, "s1", "input during backoff");
    let records = snapshot(&f, &first.agent_id);
    f.h.shutdown().expect("shutdown");
    interrupted_inference::install_agent_crash_cut(temp.path(), first.agent_id.as_str(), &records);
    let mut restored = resume_with_fresh_provider(temp.path());
    let cid = restored
        .h
        .runtime_agent_id_for_target_agent(Some(first.agent_id.as_str()))
        .expect("agent");
    make_retry_due(&mut restored.h, &cid);
    let successor = restored.request(&cid);
    // Admission IDs are process-local; freshness comes from the new connection
    // and profile, not global uniqueness of their counter.
    assert_ne!(restored.source, f.source);
    assert_eq!(preparations(&restored, &cid).len(), 1);
    assert_eq!(
        successor.agent_prompt_id,
        failed.retry.successor_agent_prompt_id
    );
    assert_eq!(successor.episode_id, failed.retry.episode_id);
    assert_eq!(successor.model, first.model);
    assert!(restored.executions(&cid).is_empty());
    restored.stage(
        &successor,
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
    );
    // Neither stale source nor stale profile can authorize this new
    // reservation.
    report_admission(
        &mut restored.h,
        &f.source,
        &first,
        1,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    report_admission(
        &mut restored.h,
        &restored.source,
        &successor,
        1,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    assert!(restored.executions(&cid).is_empty());
    restored.admit(&successor);
    restored.admit(&successor);
    restored
        .h
        .process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
    assert_execution(&restored, &cid, &successor, 1);
    let prompt = restored.executions(&cid).pop().expect("successor");
    assert!(
        serde_json::to_string(&prompt)
            .expect("prompt")
            .contains("input during backoff")
    );
    restored.succeed(&cid);
    assert_settled(
        &restored,
        &cid,
        &first.agent_id,
        &[&successor.agent_prompt_id],
    );
    restored.h.shutdown().expect("shutdown");
}

/// An explicit claim overrides cold preparation both before the automatic
/// wake and after that wake has parked behind the new profile's cooldown.
#[test]
fn cold_manual_probe_bypasses_restarted_profile_cooldown() {
    for park_first in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let owner = f.ordinary();
        let first = f.request(&owner);
        f.admit(&first);
        f.fail(
            &first,
            tau_proto::ProviderRetryCategory::Transport,
            Some(600_000),
        );
        let retry = f.h.prompt_coordination.provider_admission.retries[&owner]
            .failed
            .retry
            .clone();
        let records = snapshot(&f, &first.agent_id);
        f.h.shutdown().expect("shutdown");
        interrupted_inference::install_agent_crash_cut(
            temp.path(),
            first.agent_id.as_str(),
            &records,
        );
        let mut f = resume_provider(temp.path(), false);
        let owner =
            f.h.runtime_agent_id_for_target_agent(Some(first.agent_id.as_str()))
                .expect("agent");
        let other = f.ordinary();
        let throttle = f.request(&other);
        assert_eq!(throttle.model, first.model);
        f.admit(&throttle);
        f.fail(
            &throttle,
            tau_proto::ProviderRetryCategory::Throttle,
            Some(600_000),
        );
        let peer = f.ordinary();
        f.admit(&f.request(&peer));
        let due = f.deadline(&peer);

        if park_first {
            make_retry_due(&mut f.h, &owner);
            let automatic = f.request(&owner);
            assert_eq!(
                automatic.mode,
                tau_proto::ProviderAttemptPreparationMode::Initial
            );
            f.admit(&automatic);
            assert!(f.released(&automatic));
            assert!(f.executions(&owner).is_empty());
        } else {
            assert!(preparations(&f, &owner).is_empty());
        }
        assert!(f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
        assert!(!f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
        let probe = f.request(&owner);
        assert_eq!(
            probe.mode,
            tau_proto::ProviderAttemptPreparationMode::Manual {
                previous_agent_prompt_id: first.agent_prompt_id
            }
        );
        assert_eq!(probe.agent_prompt_id, retry.successor_agent_prompt_id);
        assert_eq!(probe.episode_id, retry.episode_id);
        assert_eq!(probe.attempt.get(), 2);
        assert_eq!(probe.model, throttle.model);
        f.admit(&probe);
        for cid in [&owner, &peer] {
            let pending = &f.h.prompt_coordination.provider_admission.pending[cid];
            assert_eq!(pending.source, f.source);
            assert_eq!(pending.profile_epoch, Some(2));
            assert_eq!(pending.request.model, probe.model);
        }
        assert_execution(&f, &owner, &probe, 1);
        assert!(f.cooling());
        f.succeed(&owner);
        assert!(!f.cooling());
        assert!(f.deadline(&peer) < due);
        f.h.shutdown().expect("shutdown");
    }
}

/// A successful standalone retry must not resume inference until its retained
/// boundary commits. Retrying publication and restoring that committed cut must
/// preserve one transaction and require fresh ordinary admission.
#[test]
fn retained_standalone_retry_boundary_gates_resumed_admission() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    enable_remote_compaction_for_test_model(&mut f.h);
    let model =
        f.h.provider_runtime
            .model_info
            .get_mut(&"test/model".into())
            .expect("model");
    model.supports_compaction = false;
    model.supports_standalone_compaction = true;
    model.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(900));
    let cid = f.ordinary();
    let agent_id = durable_agent_id_for_conversation(&f.h, &cid);
    let initial = f.request(&cid);
    f.admit(&initial);
    let prompt = f.executions(&cid).pop().expect("ordinary attempt");
    f.h.handle_extension_event_inner(
        &f.source,
        Event::ProviderResponseFinishedReported(context_overflow_response(&prompt).into()),
    )
    .expect("reactive compaction");
    let first = f.request(&cid);
    assert_eq!(
        first.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    f.admit(&first);
    let transaction = f.h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .activation_dispatch
        .clone();
    f.fail(&first, tau_proto::ProviderRetryCategory::Transport, None);
    make_retry_due(&mut f.h, &cid);
    let retry = f.request(&cid);
    assert_eq!(
        retry.operation,
        tau_proto::PromptOperation::StandaloneCompaction
    );
    assert_eq!(retry.episode_id, first.episode_id);
    assert_ne!(retry.admission_id, first.admission_id);
    assert_ne!(retry.agent_prompt_id, first.agent_prompt_id);
    assert_eq!(f.executions(&cid).len(), 2);
    f.admit(&retry);
    assert_execution(&f, &cid, &retry, 3);
    let ActivationDispatchState::Running {
        id,
        cut,
        compact_prompt_id,
        ..
    } = transaction
    else {
        panic!("running transaction");
    };
    assert!(matches!(
        &f.h.agent_runtime.agent_registry.agents[&cid].dispatch.activation_dispatch,
        ActivationDispatchState::Running { id: current, cut: current_cut, compact_prompt_id: current_prompt, active_attempt_id, .. }
            if current == &id && current_cut == &cut && current_prompt == &compact_prompt_id && active_attempt_id == &retry.agent_prompt_id
    ));
    connect_test_tool(&mut f.h, "compaction-interceptor");
    f.h.handle_extension_event(
        "compaction-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(tau_proto::EventName::AGENT_COMPACTED)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept boundary");
    f.succeed(&cid);
    reject_next_semantic_admission(&f.h);
    f.h.handle_extension_event(
        "compaction-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("reject boundary publication");
    assert!(
        f.h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert_eq!(
        event_log_count(&f.h, |e| matches!(e, Event::AgentCompacted(_))),
        0
    );
    assert_eq!(preparations(&f, &cid).len(), 3);
    assert_eq!(f.executions(&cid).len(), 3);
    assert_eq!(
        event_log_count(&f.h, |e| matches!(
            e,
            Event::AgentPromptStarted(started)
                if started.operation == tau_proto::PromptOperation::Inference
        )),
        1,
        "retained compaction cannot create a resumed checkpoint"
    );
    f.h.retry_pending_agent_publish_completion(&cid);
    f.h.retry_pending_agent_publish_completion(&cid);
    assert!(
        !f.h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert!(f.released(&retry));
    assert_eq!(
        event_log_count(&f.h, |e| matches!(e, Event::AgentCompacted(_))),
        1
    );
    assert_eq!(
        event_log_count(&f.h, |e| matches!(
            e,
            Event::AgentStandaloneCompactionStarted(_)
        )),
        1
    );
    assert_eq!(
        event_log_count(&f.h, |e| matches!(
            e,
            Event::ProviderStandaloneExecutionAccounted(_)
        )),
        2
    );
    let ordinary = f.request(&cid);
    assert_eq!(preparations(&f, &cid).len(), 4);
    assert_eq!(ordinary.operation, tau_proto::PromptOperation::Inference);
    assert_ne!(ordinary.admission_id, retry.admission_id);
    assert_ne!(ordinary.agent_prompt_id, retry.agent_prompt_id);
    assert_eq!(f.executions(&cid).len(), 3);
    f.admit(&ordinary);
    assert_execution(&f, &cid, &ordinary, 4);
    let records = snapshot(&f, &agent_id);
    let boundary = records
        .iter()
        .position(|record| matches!(record.event, Event::AgentCompacted(_)))
        .expect("committed boundary");
    // Crash after the boundary commits but before the resumed checkpoint. The
    // fresh harness must derive the obligation from durable compaction alone.
    let committed_cut = records[..=boundary].to_vec();
    tau_core::AgentTree::try_from_events(agent_id.clone(), &committed_cut)
        .expect("boundary cold replay");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(
                &record.event,
                Event::AgentPromptStarted(started)
                    if started.operation == tau_proto::PromptOperation::Inference
            ))
            .count(),
        2,
        "one initial and one resumed checkpoint"
    );
    f.succeed(&cid);
    assert_settled(&f, &cid, &agent_id, &[&ordinary.agent_prompt_id]);
    f.h.shutdown().expect("shutdown");
    interrupted_inference::install_agent_crash_cut(temp.path(), agent_id.as_str(), &committed_cut);
    let mut restored = resume_with_fresh_provider(temp.path());
    let cid = restored
        .h
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("agent");
    restored.h.drain_publish_idle_dispatches();
    let recovered = restored.request(&cid);
    assert_ne!(restored.source, f.source);
    assert_eq!(recovered.operation, tau_proto::PromptOperation::Inference);
    assert_eq!(recovered.model, ordinary.model);
    assert_eq!(preparations(&restored, &cid).len(), 1);
    assert!(restored.executions(&cid).is_empty());
    restored.admit(&recovered);
    restored.admit(&recovered);
    assert_execution(&restored, &cid, &recovered, 1);
    restored.succeed(&cid);
    assert_settled(&restored, &cid, &agent_id, &[&recovered.agent_prompt_id]);
    let replay = snapshot(&restored, &agent_id);
    assert_eq!(&replay[..committed_cut.len()], committed_cut.as_slice());
    assert_eq!(
        replay
            .iter()
            .filter(|record| matches!(record.event, Event::AgentCompacted(_)))
            .count(),
        1
    );
    assert_eq!(
        replay
            .iter()
            .filter(|record| matches!(record.event, Event::AgentStandaloneCompactionStarted(_)))
            .count(),
        1
    );
    restored.h.shutdown().expect("shutdown");
}

/// Synchronous internal-tool completion must obtain fresh admission before its
/// caller returns. A crash at that exact wait must replay the result, not rerun
/// the tool or inherit the live successor's provider reservation.
#[test]
fn immediate_internal_tool_continuation_reacquires_admission_after_restart() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    enable_test_role_tools(&mut f.h, &["self_info"]);
    let cid = f.ordinary();
    let first = f.request(&cid);
    f.admit(&first);
    let prompt = f.executions(&cid).pop().expect("initial");
    f.h.handle_extension_event_inner(
        &f.source,
        Event::ProviderResponseFinishedReported(
            provider_tool_response(
                &prompt,
                "immediate-self-info",
                "self_info",
                CborValue::Map(Vec::new()),
            )
            .into(),
        ),
    )
    .expect("tool terminal");
    let successor = f.request(&cid);
    assert!(f.released(&first));
    assert_ne!(successor.admission_id, first.admission_id);
    assert_eq!(f.executions(&cid).len(), 1);
    let records = snapshot(&f, &first.agent_id);
    assert_eq!(records.iter().filter(|r| matches!(&r.event, Event::ProviderToolResult(result) if result.call_id.as_str() == "immediate-self-info")).count(), 1);
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(&r.event, Event::AgentInferenceDispatchStarted(_)))
            .count(),
        1
    );
    // Prove the immediate live path executes the exact successor too.
    f.admit(&successor);
    assert_execution(&f, &cid, &successor, 2);
    f.succeed(&cid);
    assert_settled(
        &f,
        &cid,
        &first.agent_id,
        &[&first.agent_prompt_id, &successor.agent_prompt_id],
    );
    f.h.shutdown().expect("shutdown");
    interrupted_inference::install_agent_crash_cut(temp.path(), first.agent_id.as_str(), &records);
    let mut restored = resume_with_fresh_provider(temp.path());
    let cid = restored
        .h
        .runtime_agent_id_for_target_agent(Some(first.agent_id.as_str()))
        .expect("agent");
    restored.h.drain_publish_idle_dispatches();
    let recovered = restored.request(&cid);
    assert_ne!(restored.source, f.source);
    assert_eq!(preparations(&restored, &cid).len(), 1);
    assert!(restored.executions(&cid).is_empty());
    restored.admit(&recovered);
    assert_execution(&restored, &cid, &recovered, 1);
    restored.succeed(&cid);
    assert_settled(
        &restored,
        &cid,
        &first.agent_id,
        &[&first.agent_prompt_id, &recovered.agent_prompt_id],
    );
    let replay = snapshot(&restored, &first.agent_id);
    assert_eq!(&replay[..records.len()], records.as_slice());
    assert_eq!(replay.iter().filter(|r| matches!(&r.event, Event::ProviderToolResult(result) if result.call_id.as_str() == "immediate-self-info")).count(), 1);
    restored.h.shutdown().expect("shutdown");
}

/// Semantic publication rejection must retain the terminal without consuming
/// successor capacity. The consumed old grant is retired exactly once.
#[test]
fn retained_terminal_does_not_prepare_successor_before_commit() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let cid = f.ordinary();
    let first = f.request(&cid);
    f.admit(&first);
    connect_test_tool(&mut f.h, "terminal-interceptor");
    f.h.handle_extension_event(
        "terminal-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    let prompt = f.executions(&cid).pop().expect("initial");
    let mut response = standalone_compaction_success_response(&prompt, "continue");
    response.stop_reason = tau_proto::ProviderStopReason::Continue;
    f.h.handle_extension_event_inner(
        &f.source,
        Event::ProviderResponseFinishedReported(response.into()),
    )
    .expect("terminal");
    reject_next_semantic_admission(&f.h);
    f.h.handle_extension_event(
        "terminal-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("reject publication");
    assert!(
        f.h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    assert_eq!(
        event_log_count(&f.h, |e| matches!(e, Event::ProviderResponseFinished(_))),
        0
    );
    assert_eq!(preparations(&f, &cid).len(), 1);
    assert_eq!(f.executions(&cid).len(), 1);
    f.h.retry_pending_agent_publish_completion(&cid);
    f.h.retry_pending_agent_publish_completion(&cid);
    assert!(f.released(&first));
    assert_eq!(f.frames.lock().expect("frames").iter().filter(|frame| matches!(
        peel_inner_event(&frame.frame), Some(Event::AgentProviderAttemptReleaseRequested(release)) if release.admission_id == first.admission_id
    )).count(), 1);
    assert_eq!(preparations(&f, &cid).len(), 2);
    let successor = f.request(&cid);
    assert_ne!(successor.admission_id, first.admission_id);
    f.admit(&successor);
    assert_execution(&f, &cid, &successor, 2);
    f.succeed(&cid);
    f.h.handle_extension_event(
        "terminal-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("successor terminal");
    assert_settled(
        &f,
        &cid,
        &first.agent_id,
        &[&first.agent_prompt_id, &successor.agent_prompt_id],
    );
    f.h.shutdown().expect("shutdown");
}

/// Check actual directed Execute correlation, not just checkpoint creation.
fn assert_execution(
    f: &PolicyHarness,
    cid: &AgentId,
    request: &tau_proto::ProviderAttemptPreparation,
    total: usize,
) {
    assert_eq!(f.executions(cid).len(), total);
    assert_eq!(f.frames.lock().expect("frames").iter().filter(|frame| matches!(
        peel_inner_event(&frame.frame),
        Some(Event::AgentProviderAttemptExecuteRequested(execute))
            if execute.admission_id == request.admission_id && execute.prompt.agent_prompt_id == request.agent_prompt_id
    )).count(), 1);
}

/// Capture the durable cut used by both live/replay checks and cold
/// restoration.
fn snapshot(
    f: &PolicyHarness,
    agent_id: &tau_proto::AgentId,
) -> Vec<tau_core::PersistedAgentEvent> {
    f.h.session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("records")
        .to_vec()
}

/// Connect admission during startup, so recovered work cannot escape over a
/// legacy route before this test observes its first preparation.
fn resume_with_fresh_provider(root: &std::path::Path) -> PolicyHarness {
    resume_provider(root, true)
}

fn resume_provider(root: &std::path::Path, switch_model: bool) -> PolicyHarness {
    let captured = Arc::new(Mutex::new(None));
    let output = captured.clone();
    let h = quiet_provider_harness_for_with_start_reason_storage_mode_and_hook(
        "s1",
        root,
        tau_proto::SessionStartReason::Resume,
        crate::HarnessStorageMode::Durable,
        Some(Box::new(move |h| {
            if switch_model {
                provider_responses::add_routed_test_model(h, "other/model");
                h.config.selected_model = Some("other/model".into());
                for agent in h.agent_runtime.agent_registry.agents.values_mut() {
                    agent.identity.model_override = Some("other/model".into());
                }
            }
            let frames = PolicyHarness::configure_provider(h, "restarted-provider", 2);
            *output.lock().expect("capture") = Some(frames);
        })),
    )
    .expect("resume");
    let frames = captured.lock().expect("capture").take().expect("provider");
    PolicyHarness {
        h,
        source: crate::test_connection_id("restarted-provider"),
        frames,
        epoch: 2,
    }
}

/// A completed ordinary turn has one finish, single canonical terminals, no
/// retained publication/admission, and an independently replayable journal.
fn assert_settled(
    f: &PolicyHarness,
    cid: &AgentId,
    agent_id: &tau_proto::AgentId,
    prompts: &[&tau_proto::AgentPromptId],
) {
    assert!(matches!(
        f.h.agent_runtime.agent_registry.agents[cid].turn.turn_state,
        AgentTurnState::Idle
    ));
    assert!(
        !f.h.prompt_coordination
            .provider_admission
            .pending
            .contains_key(cid)
    );
    assert!(
        !f.h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(cid)
    );
    let records = snapshot(f, agent_id);
    tau_core::AgentTree::try_from_events(agent_id.clone(), &records).expect("cold replay");
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.event, Event::AgentOuterTurnFinished(_)))
            .count(),
        1
    );
    for prompt in prompts {
        assert_eq!(records.iter().filter(|r| matches!(&r.event, Event::ProviderResponseFinished(response) if &response.agent_prompt_id == *prompt)).count(), 1);
    }
}

/// A failed standalone preflight owns the partial answer even across a
/// model switch. Neither the crash cut nor its repaired journal may prepare
/// the old model or keep the original turn open.
#[test]
fn explicit_response_continuation_failed_preflight() {
    use crate::harness::tests::lifecycle::response_continuation::{
        enable_partial_preflight, partial_response,
    };
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("start");
    enable_partial_preflight(&mut h);
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("answer".into()))
        .expect("dispatch");
    let first = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(partial_response(&first))
        .expect("partial");
    let compact = read_nth_prompt_created(&h, 1);
    let mut failure = standalone_compaction_success_response(&compact, "unused");
    failure.output_items.clear();
    failure.error = Some("failed preflight".into());
    h.handle_provider_response_finished(failure)
        .expect("failure");
    h.drain_publish_idle_dispatches();
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(first.agent_id.as_str())
        .expect("records");
    let end = records
        .iter()
        .position(|r| matches!(r.event, Event::AgentStandaloneCompactionFailed(_)))
        .expect("failure");
    let cut = records[..=end].to_vec();
    let tree = tau_core::AgentTree::try_from_events(first.agent_id.clone(), &cut).expect("replay");
    let turn = tree.response_continuation_outer_turn().expect("turn");
    assert!(tree.pending_response_continuation().is_none());
    assert_eq!(
        tree.response_continuation_finish_repair().as_ref(),
        Some(&turn)
    );
    let settled = |records: &[tau_core::PersistedAgentEvent]| {
        assert_eq!(records.iter().filter(|r| {
            matches!(&r.event, Event::AgentOuterTurnFinished(f)
                if f.outer_turn_id == turn && f.disposition == tau_proto::AgentOuterTurnDisposition::Settled)
        }).count(), 1);
    };
    settled(&records);
    h.shutdown().expect("shutdown");
    interrupted_inference::install_agent_crash_cut(temp.path(), first.agent_id.as_str(), &cut);
    for restart in 0..2 {
        let mut f = resume_provider(temp.path(), true);
        let cid =
            f.h.runtime_agent_id_for_target_agent(Some(first.agent_id.as_str()))
                .expect("agent");
        f.h.drain_publish_idle_dispatches();
        assert!(!f.h.has_deferred_prompt_dispatch_for(&cid));
        assert!(preparations(&f, &cid).is_empty());
        assert!(f.executions(&cid).is_empty());
        assert_eq!(
            event_log_count(&f.h, |e| matches!(e, Event::AgentPromptCreated(_))),
            0
        );
        settled(&snapshot(&f, &first.agent_id));
        if restart == 1 {
            // A new model can start a later turn. The old blocked transaction
            // must not mask the new response before its own checkpoint.
            f.h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("later".into()))
                .expect("new turn");
            let later = read_nth_prompt_created(&f.h, 0);
            assert_eq!(later.model, tau_proto::ModelId::from("other/model"));
            f.h.handle_provider_response_finished(partial_response(&later))
                .expect("later partial");
            let records = snapshot(&f, &first.agent_id);
            let end = records
                .iter()
                .position(|r| {
                    matches!(&r.event, Event::ProviderResponseFinished(response)
                    if response.agent_prompt_id == later.agent_prompt_id)
                })
                .expect("later partial");
            let tree =
                tau_core::AgentTree::try_from_events(first.agent_id.clone(), &records[..=end])
                    .expect("later replay");
            assert!(matches!(
                tree.standalone_compaction_recovery(),
                Some(tau_core::StandaloneCompactionRecovery::Blocked { .. })
            ));
            assert_eq!(
                tree.pending_response_continuation()
                    .expect("fresh debt")
                    .agent_prompt_id,
                later.agent_prompt_id
            );
        }
        f.h.shutdown().expect("shutdown");
        wait_for_session_unlock(temp.path(), "s1");
    }
}
