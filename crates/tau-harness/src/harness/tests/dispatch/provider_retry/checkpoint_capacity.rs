//! A retry owns its reserved finite attempt until the successor checkpoint
//! commits.

use tau_proto::ProviderAttemptAdmissionStage::{Prepared, Ready};

use super::*;

#[test]
fn capacity_rejected_retry_checkpoint_resumes_exact_attempt() {
    check_held_retry(Cancel::Never);
}

#[test]
fn capacity_rejected_retry_checkpoint_remains_cancellable() {
    check_held_retry(Cancel::AfterParking);
}

#[test]
fn capacity_rejected_retry_checkpoint_settles_intercepted_cancel() {
    check_held_retry(Cancel::DuringCheckpoint);
}

enum Cancel {
    Never,
    DuringCheckpoint,
    AfterParking,
}

fn check_held_retry(cancel: Cancel) {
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
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("initial".into()))
        .expect("initial dispatch");
    let request = |h: &Harness| {
        h.prompt_coordination.provider_admission.pending[&cid]
            .request
            .clone()
    };
    let first = request(&h);
    h.handle_extension_event_inner(
        &source,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: first.model.provider.clone(),
            profile_epoch: 1,
        }),
    )
    .expect("current profile");
    for stage in [Prepared, Ready] {
        report_admission(&mut h, &source, &first, 1, stage);
    }
    fail_transport(&mut h, first.agent_id.clone(), &first.agent_prompt_id);
    let failed = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .clone();
    make_retry_due(&mut h, &cid);
    let reserved = request(&h);
    assert_eq!(
        reserved.agent_prompt_id,
        failed.retry.successor_agent_prompt_id
    );
    assert_eq!(reserved.episode_id, first.episode_id);
    assert_eq!(
        reserved.attempt,
        tau_proto::ProviderAttempt::new(2).expect("second attempt")
    );
    report_admission(&mut h, &source, &reserved, 1, Prepared);
    // Even an explicit same-head selection must preserve the due retry's grant.
    let head = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("retry head");
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: reserved.agent_id.clone(),
            head: tau_proto::AgentHead::Node(head),
        }),
    );
    assert_eq!(request(&h), reserved);
    if matches!(cancel, Cancel::DuringCheckpoint) {
        connect_test_tool(&mut h, "checkpoint-interceptor");
        h.handle_extension_event(
            "checkpoint-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept");
        report_admission(&mut h, &source, &reserved, 1, Ready);
        h.handle_cancel_prompt(
            crate::harness::harness_connection_id(),
            &tau_proto::UiCancelPrompt {
                session_id: h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(first.agent_id.clone()),
                agent_prompt_id: Some(reserved.agent_prompt_id.clone()),
            },
        );
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_cancel
                .is_some()
        );
        reject_next_semantic_admission(&h);
        h.handle_extension_event(
            "checkpoint-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("checkpoint");
    } else {
        reject_next_semantic_admission(&h);
        report_admission(&mut h, &source, &reserved, 1, Ready);
        assert_eq!(
            h.prompt_coordination.provider_admission.retries[&cid].failed,
            failed
        );
    }
    let executions = || {
        frames
            .lock()
            .expect("provider frames")
            .iter()
            .filter_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::AgentProviderAttemptExecuteRequested(execute)) => Some((
                    execute.admission_id.clone(),
                    execute.prompt.agent_prompt_id.clone(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(executions().len(), 1);
    assert!(frames.lock().expect("provider frames").iter().any(|frame|
        matches!(peel_inner_event(&frame.frame), Some(Event::AgentProviderAttemptReleaseRequested(release)) if release.admission_id == reserved.admission_id)
    ));
    if !matches!(cancel, Cancel::DuringCheckpoint) {
        h.checkpoint_or_send_prompt(&cid, None);
    }
    let preparations = || {
        frames
            .lock()
            .expect("provider frames")
            .iter()
            .filter(|frame| {
                matches!(
                    peel_inner_event(&frame.frame),
                    Some(Event::AgentProviderAttemptPrepareRequested(_))
                )
            })
            .count()
    };
    assert_eq!(
        preparations(),
        2,
        "only the initial and rejected preparations before capacity returns"
    );
    assert!(
        !h.prompt_coordination
            .provider_admission
            .pending
            .contains_key(&cid)
    );
    if matches!(cancel, Cancel::AfterParking) {
        assert!(h.cancel_provider_retry(&cid, Some(&reserved.agent_prompt_id)));
    }
    h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
    report_admission(&mut h, &source, &reserved, 1, Ready);
    h.handle_publication_capacity_ready();
    if !matches!(cancel, Cancel::Never) {
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_cancel
                .is_none()
        );
        assert_eq!(
            event_log_count(
                &h,
                |event| matches!(event, Event::UiCancelPrompt(stop) if stop.agent_prompt_id.as_ref() == Some(&first.agent_prompt_id))
            ),
            1
        );
        assert_eq!(
            event_log_count(
                &h,
                |event| matches!(event, Event::AgentPromptTerminated(term) if term.agent_prompt_id == first.agent_prompt_id && term.reason == tau_proto::AgentPromptTerminationReason::Canceled)
            ),
            1
        );
        assert_eq!(preparations(), 2);
        assert!(
            h.session_runtime
                .agent_store
                .agent(first.agent_id.as_str())
                .expect("agent tree")
                .pending_inference_retry()
                .is_none()
        );
        assert!(
            !h.prompt_coordination
                .provider_admission
                .pending
                .contains_key(&cid)
        );
        assert_eq!(executions().len(), 1);
    } else {
        let fresh = request(&h);
        assert_ne!(fresh.admission_id, reserved.admission_id);
        let mut expected = reserved.clone();
        expected.admission_id.clone_from(&fresh.admission_id);
        assert_eq!(fresh, expected);
        report_admission(&mut h, &source, &fresh, 1, Prepared);
        // The replacement is prepared on the same provider and epoch, but
        // only its own admission ID can authorize execution.
        report_admission(&mut h, &source, &reserved, 1, Ready);
        assert_eq!(
            executions().len(),
            1,
            "released grant cannot execute the successor"
        );
        for _ in 0..2 {
            report_admission(&mut h, &source, &fresh, 1, Ready);
        }
        h.handle_publication_capacity_ready();
        assert_eq!(
            executions(),
            vec![
                (first.admission_id, first.agent_prompt_id),
                (fresh.admission_id, reserved.agent_prompt_id)
            ]
        );
    }
    h.shutdown().expect("shutdown");
}
