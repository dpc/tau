//! Model selection must not rewrite the authority of a durable retry.

use tau_config::settings::RoleCompaction;

use super::*;

/// Publishes a selectable alternate without changing the fixture's default.
fn register_alternate(f: &mut PolicyHarness, name: &str) -> tau_proto::ModelId {
    let alternate: tau_proto::ModelId = name.into();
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
        let alternate = register_alternate(&mut f, "test/alternate");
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
        assert_ne!(alternate, request.model);
        f.stage(&request, tau_proto::ProviderAttemptAdmissionStage::Prepared);
        if executed {
            f.stage(&request, tau_proto::ProviderAttemptAdmissionStage::Ready);
        }
        assert_eq!(f.executions(&cid).len(), usize::from(executed));
        f.h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: f.h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(agent_id),
                model: alternate.clone(),
            },
        )
        .expect("select alternate during standalone");
        assert_eq!(
            f.h.model_for_agent_role(&f.h.agent_runtime.agent_registry.agents[&cid]),
            Some(alternate)
        );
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
    let alternate = register_alternate(&mut f, "other/model");
    f.h.provider_runtime
        .model_info
        .get_mut(&alternate)
        .expect("alternate")
        .max_input_tokens = Some(tau_proto::TokenCount::new(100_000));
    f.h.provider_runtime
        .model_info
        .get_mut(&original)
        .expect("original")
        .context_window = tau_proto::TokenCount::new(200_000);
    f.h.config
        .available_roles
        .get_mut(&f.h.config.selected_role)
        .expect("role")
        .inference_compaction = Some(RoleCompaction::Reserve(100_001));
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
    f.h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next".to_owned()))
        .expect("fresh dispatch");
    assert!(event_log_events(&f.h).iter().any(|event| matches!(
        event, Event::HarnessNotice(notice) if notice.message.contains("inference_compaction.reserve") && notice.message.contains("other/model")
    )));
    assert!(
        !f.h.prompt_coordination
            .provider_admission
            .pending
            .contains_key(&cid)
    );
    f.h.shutdown().expect("shutdown");
}

/// A manual retry owns one execution, not the next turn's provider alias.
#[test]
fn manual_retry_preserves_selected_provider_alias_for_next_turn() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let alternate = register_alternate(&mut f, "other/model");
    f.h.process_provider_profile_epoch(
        &f.source,
        tau_proto::ProviderProfileEpochReport {
            provider: alternate.provider.clone(),
            profile_epoch: 1,
        },
    );
    std::fs::write(
        temp.path().join("harness.yaml"),
        "aliases:\n  providers:\n    alternate: other\n",
    )
    .expect("config");
    f.h.config.accepted_harness_settings.provider_aliases =
        tau_config::settings::load_harness_settings_in(&tau_config::settings::TauDirs {
            config_dir: Some(temp.path().to_owned()),
            state_dir: None,
        })
        .expect("load alias")
        .provider_aliases;
    let cid = f.ordinary();
    let first = f.request(&cid);
    f.admit(&first);
    f.fail(&first, tau_proto::ProviderRetryCategory::Transport, None);
    f.h.handle_ui_agent_model_select(
        crate::harness::harness_connection_id(),
        tau_proto::UiAgentModelSelect {
            session_id: f.h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(first.agent_id.clone()),
            model: "alternate/model".into(),
        },
    )
    .expect("select provider alias");
    assert!(f.h.retry_provider_attempt_now(&cid, Some(&first.agent_prompt_id)));
    let retry = f.request(&cid);
    f.admit(&retry);
    assert_eq!(f.executions(&cid)[1].model, first.model);
    f.succeed(&cid);
    f.h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next".to_owned()))
        .expect("fresh dispatch");
    let fresh = f.request(&cid);
    f.admit(&fresh);
    assert_eq!(f.executions(&cid)[2].model, alternate);
    f.succeed(&cid);
    f.h.shutdown().expect("shutdown");
}

/// The captured model can itself become invalid while waiting for admission.
/// The reserved successor must close locally and return its worker slot.
#[test]
fn retry_with_invalidated_reserve_releases_ready_grant() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let cid = f.ordinary();
    let first = f.request(&cid);
    f.admit(&first);
    f.fail(&first, tau_proto::ProviderRetryCategory::Transport, None);
    make_retry_due(&mut f.h, &cid);
    let retry = f.request(&cid);
    f.stage(&retry, tau_proto::ProviderAttemptAdmissionStage::Prepared);
    let window = f.h.provider_runtime.model_info[&retry.model]
        .context_window
        .get();
    f.h.config
        .available_roles
        .get_mut(&f.h.config.selected_role)
        .expect("role")
        .inference_compaction = Some(RoleCompaction::Reserve(window + 1));
    for _ in 0..2 {
        f.stage(&retry, tau_proto::ProviderAttemptAdmissionStage::Ready);
    }
    assert_eq!(f.executions(&cid).len(), 1);
    assert_eq!(f.release_count(&retry), 1);
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event, Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == retry.agent_prompt_id
                && response.stop_reason == tau_proto::ProviderStopReason::Error
        )),
        1
    );
    f.h.shutdown().expect("shutdown");
}

/// A pause follows its failed model, even if the user switches back to
/// that model while another route's retry is waiting for a grant.
#[test]
fn compaction_pause_only_blocks_the_failed_route() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let alternate = register_alternate(&mut f, "test/alternate");
    let cid = f.compact();
    let compact = f.request(&cid);
    f.admit(&compact);
    let mut failure = standalone_compaction_success_response(&f.executions(&cid)[0], "unused");
    failure.output_items.clear();
    failure.error = Some("failed compaction".into());
    f.h.handle_provider_response_finished(failure)
        .expect("failure");
    assert!(f.h.inference_compaction_failure(&cid, None).is_some());
    let select = |f: &mut PolicyHarness, model| {
        f.h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: f.h.session_runtime.current_session_id.clone(),
                target_agent_id: Some(compact.agent_id.clone()),
                model,
            },
        )
        .expect("select model");
    };
    select(&mut f, alternate.clone());
    f.h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("work".to_owned()))
        .expect("dispatch");
    let first = f.request(&cid);
    assert_eq!(first.model, alternate);
    f.admit(&first);
    f.fail(&first, tau_proto::ProviderRetryCategory::Transport, None);
    make_retry_due(&mut f.h, &cid);
    let retry = f.request(&cid);
    f.stage(&retry, tau_proto::ProviderAttemptAdmissionStage::Prepared);
    select(&mut f, compact.model.clone());
    f.stage(&retry, tau_proto::ProviderAttemptAdmissionStage::Ready);
    let executions = f.executions(&cid);
    assert_eq!(executions.len(), 3);
    assert_eq!(executions[2].model, alternate);
    assert_eq!(executions[2].agent_prompt_id, retry.agent_prompt_id);
    f.succeed(&cid);
    assert!(f.h.inference_compaction_failure(&cid, None).is_some());
    f.h.shutdown().expect("shutdown");
}
