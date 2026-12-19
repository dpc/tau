//! A retry owns its reserved finite attempt until the successor checkpoint
//! commits.

use tau_proto::ProviderAttemptAdmissionStage::{Prepared, Ready};

use super::*;

#[test]
fn capacity_rejected_retry_checkpoint_resumes_exact_attempt() {
    check_held_retry(false);
}

#[test]
fn capacity_rejected_retry_checkpoint_remains_cancellable() {
    check_held_retry(true);
}

fn check_held_retry(cancel: bool) {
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
    reject_next_semantic_admission(&h);
    report_admission(&mut h, &source, &reserved, 1, Ready);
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
    assert_eq!(
        h.prompt_coordination.provider_admission.retries[&cid].failed,
        failed
    );
    assert!(frames.lock().expect("provider frames").iter().any(|frame|
        matches!(peel_inner_event(&frame.frame), Some(Event::AgentProviderAttemptReleaseRequested(release)) if release.admission_id == reserved.admission_id)
    ));
    h.checkpoint_or_send_prompt(&cid, None);
    assert_eq!(
        frames
            .lock()
            .expect("provider frames")
            .iter()
            .filter(|frame| matches!(
                peel_inner_event(&frame.frame),
                Some(Event::AgentProviderAttemptPrepareRequested(_))
            ))
            .count(),
        2,
        "only the initial and rejected preparations before capacity returns"
    );
    assert!(
        !h.prompt_coordination
            .provider_admission
            .pending
            .contains_key(&cid)
    );
    if cancel {
        assert!(h.cancel_provider_retry(&cid, Some(&reserved.agent_prompt_id)));
    }
    h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
    report_admission(&mut h, &source, &reserved, 1, Ready);
    h.handle_publication_capacity_ready();
    if cancel {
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
        for stage in [Prepared, Ready, Ready] {
            report_admission(&mut h, &source, &fresh, 1, stage);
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
