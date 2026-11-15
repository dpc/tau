//! Initial admission must follow live selection until a durable owner exists.

use super::*;

/// Editing the role of a role-following agent must retire its pending old-model
/// grant rather than strand the first turn when that grant becomes ready.
#[test]
fn role_model_update_replaces_initial_admission() {
    initial_selection_change_replaces_admission(false);
}

/// A live duplicate-model declaration can change the winning source without
/// disconnecting the old provider; its unused reservation must be retired.
#[test]
fn live_route_update_replaces_initial_admission() {
    initial_selection_change_replaces_admission(true);
}

/// Exercise real selection mutations and exact-source reports, including late
/// grants, then require one checkpoint, execution, terminal, and outer finish.
fn initial_selection_change_replaces_admission(route_change: bool) {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let old_frames = connect_ready_configured_extension(
        &mut h,
        "winner-a",
        "winner-a",
        tau_proto::ClientKind::Provider,
    );
    let new_frames = connect_ready_configured_extension(
        &mut h,
        "winner-z",
        "winner-z",
        tau_proto::ClientKind::Provider,
    );
    let old_source = crate::test_connection_id("winner-a");
    let new_source = crate::test_connection_id("winner-z");
    for source in [&old_source, &new_source] {
        h.extensions
            .entries
            .get_mut(source)
            .expect("provider")
            .peer_capabilities
            .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    }
    let original: tau_proto::ModelId = "test/model".into();
    let alternate: tau_proto::ModelId = "test/alternate".into();
    let original_info = h.provider_runtime.model_info[&original].clone();
    let mut alternate_info = original_info.clone();
    alternate_info.id = alternate.clone();
    alternate_info.default_affinity = -1;
    h.handle_extension_event_inner(
        &old_source,
        Event::ProviderModelsDeclared(tau_proto::ProviderModelsDeclared {
            models: vec![original_info.clone(), alternate_info],
        }),
    )
    .expect("initial declaration");
    let cid = ensure_test_user_agent(&mut h);
    let agent = &h.agent_runtime.agent_registry.agents[&cid];
    assert_eq!(agent.identity.model_override, None);
    let role = h.role_name_for_agent(agent);
    h.handle_ui_role_update(
        crate::harness::harness_connection_id(),
        tau_proto::UiRoleUpdate {
            role: role.clone(),
            action: tau_proto::UiRoleUpdateAction::SetModel {
                model: Some(original.clone()),
            },
        },
    )
    .expect("initial role model");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("initial".to_owned()))
        .expect("dispatch");
    let old = h.prompt_coordination.provider_admission.pending[&cid]
        .request
        .clone();
    assert_eq!(old.model, original);
    assert_eq!(
        h.prompt_coordination.provider_admission.pending[&cid].source,
        old_source
    );
    let (selected, selected_source, selected_frames) = if route_change {
        h.handle_extension_event_inner(
            &new_source,
            Event::ProviderModelsDeclared(tau_proto::ProviderModelsDeclared {
                models: vec![original_info],
            }),
        )
        .expect("winning live declaration");
        (original, &new_source, &new_frames)
    } else {
        h.handle_ui_role_update(
            crate::harness::harness_connection_id(),
            tau_proto::UiRoleUpdate {
                role,
                action: tau_proto::UiRoleUpdateAction::SetModel {
                    model: Some(alternate.clone()),
                },
            },
        )
        .expect("change role model");
        (alternate, &old_source, &old_frames)
    };
    for source in [&old_source, &new_source] {
        h.handle_extension_event_inner(
            source,
            Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
                provider: old.model.provider.clone(),
                profile_epoch: 1,
            }),
        )
        .expect("profile");
    }
    for stage in [
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    ] {
        report_admission(&mut h, &old_source, &old, 1, stage);
    }
    h.try_advance_queue();
    let replacement = h.prompt_coordination.provider_admission.pending[&cid]
        .request
        .clone();
    assert_ne!(
        replacement.admission_id, old.admission_id,
        "obsolete admission must be replaced"
    );
    assert_eq!(replacement.model, selected);
    assert_eq!(
        &h.prompt_coordination.provider_admission.pending[&cid].source,
        selected_source
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::AgentInferenceDispatchStarted(_)
        )),
        0
    );
    assert_eq!(old_frames.lock().expect("frames").iter().filter(|frame| matches!(
        peel_inner_event(&frame.frame), Some(Event::AgentProviderAttemptReleaseRequested(release))
        if release.admission_id == old.admission_id
    )).count(), 1);
    assert_eq!(selected_frames.lock().expect("frames").iter().filter(|frame| matches!(
        peel_inner_event(&frame.frame), Some(Event::AgentProviderAttemptPrepareRequested(prepare))
        if prepare.admission_id == replacement.admission_id
    )).count(), 1);
    // A stale Ready cannot clear or consume the replacement while it waits.
    report_admission(
        &mut h,
        &old_source,
        &old,
        1,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    assert_eq!(
        h.prompt_coordination.provider_admission.pending[&cid].request,
        replacement
    );
    for stage in [
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    ] {
        report_admission(&mut h, selected_source, &replacement, 1, stage);
    }
    report_admission(
        &mut h,
        &old_source,
        &old,
        1,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    );
    let executions = [&old_frames, &new_frames]
        .into_iter()
        .flat_map(|frames| {
            frames
                .lock()
                .expect("frames")
                .iter()
                .filter_map(|frame| match peel_inner_event(&frame.frame) {
                    Some(Event::AgentProviderAttemptExecuteRequested(execute)) => {
                        Some(execute.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(executions.len(), 1);
    let execution = &executions[0];
    assert_eq!(execution.admission_id, replacement.admission_id);
    assert_eq!(
        execution.prompt.agent_prompt_id,
        replacement.agent_prompt_id
    );
    assert_eq!(execution.prompt.model, selected);
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::AgentInferenceDispatchStarted(_)
        )),
        1
    );
    let response = standalone_compaction_success_response(&execution.prompt, "done");
    for _ in 0..2 {
        h.handle_extension_event_inner(
            selected_source,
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
