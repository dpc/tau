//! Model selection must not rewrite the authority of a durable retry.

use super::*;

/// Publishes a selectable alternate without changing the fixture's default.
fn register_alternate(f: &mut PolicyHarness) -> tau_proto::ModelId {
    let alternate: tau_proto::ModelId = "test/alternate".into();
    let mut info = f.h.provider_runtime.model_info[&"test/model".into()].clone();
    info.id = alternate.clone();
    info.default_affinity = -1;
    f.h.provider_runtime
        .model_info
        .insert(alternate.clone(), info);
    f.h.provider_runtime
        .available_models
        .push(alternate.clone());
    f.h.provider_runtime
        .model_routes
        .insert(alternate.clone(), f.source.clone());
    alternate
}

/// UI selection must not release or reprepare a durable standalone owner,
/// whether it is still waiting for admission or already executing paid work.
#[test]
fn model_selection_preserves_standalone_admission_before_and_after_execute() {
    for executed in [false, true] {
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
        let alternate = register_alternate(&mut f);
        let cid = ensure_test_user_agent(&mut f.h);
        let agent_id = durable_agent_id_for_conversation(&f.h, &cid);
        f.h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(&agent_id),
        );
        let request = f.request(&cid);
        assert_eq!(
            request.operation,
            tau_proto::PromptOperation::StandaloneCompaction
        );
        f.stage(&request, tau_proto::ProviderAttemptAdmissionStage::Prepared);
        if executed {
            f.stage(&request, tau_proto::ProviderAttemptAdmissionStage::Ready);
        }
        f.h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: f.h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(agent_id),
                model: alternate,
            },
        )
        .expect("select alternate during standalone");
        assert_eq!(f.request(&cid), request);
        assert!(!f.released(&request));
        if !executed {
            f.stage(&request, tau_proto::ProviderAttemptAdmissionStage::Ready);
        }
        assert_eq!(f.executions(&cid).len(), 1);
        assert_eq!(f.executions(&cid)[0].model, request.model);
        assert_eq!(
            f.frames
                .lock()
                .expect("frames")
                .iter()
                .filter(|frame| matches!(
                    peel_inner_event(&frame.frame),
                    Some(Event::AgentProviderAttemptPrepareRequested(_))
                ))
                .count(),
            1
        );
        f.h.shutdown().expect("shutdown");
    }
}

/// An admitted retry retains its captured model and reserved successor through
/// real UI selection, unlike an initial uncheckpointed preparation.
#[test]
fn model_selection_preserves_prepared_durable_retry() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let original: tau_proto::ModelId = "test/model".into();
    let alternate: tau_proto::ModelId = "test/alternate".into();
    let mut info = f.h.provider_runtime.model_info[&original].clone();
    info.id = alternate.clone();
    info.default_affinity = -1;
    f.h.provider_runtime
        .model_info
        .insert(alternate.clone(), info);
    f.h.provider_runtime
        .available_models
        .push(alternate.clone());
    f.h.provider_runtime
        .model_routes
        .insert(alternate.clone(), f.source.clone());
    let cid = f.ordinary();
    let first = f.request(&cid);
    f.admit(&first);
    f.fail(&first, tau_proto::ProviderRetryCategory::Transport, None);
    make_retry_due(&mut f.h, &cid);
    let retry = f.request(&cid);
    assert_ne!(retry.admission_id, first.admission_id);
    f.stage(&retry, tau_proto::ProviderAttemptAdmissionStage::Prepared);
    f.h.handle_ui_agent_model_select(
        crate::harness::harness_connection_id(),
        tau_proto::UiAgentModelSelect {
            session_id: f.h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(retry.agent_id.clone()),
            model: alternate,
        },
    )
    .expect("select alternate during durable retry");
    assert_eq!(f.request(&cid), retry);
    assert!(!f.released(&retry));
    f.stage(&retry, tau_proto::ProviderAttemptAdmissionStage::Ready);
    let executions = f.executions(&cid);
    assert_eq!(executions.len(), 2);
    assert_eq!(executions[1].model, original);
    assert_eq!(executions[1].agent_prompt_id, retry.agent_prompt_id);
    f.succeed(&cid);
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::AgentOuterTurnFinished(_)
        )),
        1
    );
    assert!(
        !f.h.prompt_coordination
            .provider_admission
            .pending
            .contains_key(&cid)
    );
    f.h.shutdown().expect("shutdown");
}
