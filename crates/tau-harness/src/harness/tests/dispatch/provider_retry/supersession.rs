//! Only a lost delivery may yield to fresh input. Live preparation and a
//! failure report admitted before disconnect both own their checkpoint.

use tau_proto::ProviderAttemptAdmissionStage::{Prepared, Ready};

use super::*;

fn intercept(h: &mut Harness, event: tau_proto::EventName) {
    connect_test_tool(h, "gate");
    h.handle_extension_event(
        "gate",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(event)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
}

fn pass(h: &mut Harness) {
    h.handle_extension_event(
        "gate",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass");
}

fn submit(h: &mut Harness, agent: &tau_proto::AgentId, text: &str) {
    submit_authenticated_ui_prompt(h, agent.clone(), text, tau_proto::PromptMessageClass::User)
        .expect("submit authenticated UI prompt");
}

#[test]
fn replacement_preparation_preserves_live_checkpoint() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let model: tau_proto::ModelId = "test/model".into();
    let info = h.provider_runtime.model_info[&model].clone();
    let old = h.provider_runtime.model_routes[&model].clone();
    intercept(
        &mut h,
        tau_proto::EventName::AGENT_INFERENCE_DISPATCH_STARTED,
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("initial".into()))
        .expect("dispatch");
    h.handle_disconnect(&old);
    let frames = connect_ready_configured_extension(
        &mut h,
        "replacement",
        "replacement",
        tau_proto::ClientKind::Provider,
    );
    let source = crate::test_connection_id("replacement");
    h.extensions
        .entries
        .get_mut(&source)
        .expect("provider")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    h.publish_provider_models_update(
        &source,
        crate::test_extension_name("replacement"),
        tau_proto::ProviderModelsDeclared { models: vec![info] },
    );
    pass(&mut h);
    let request = h.prompt_coordination.provider_admission.pending[&cid]
        .request
        .clone();
    h.handle_extension_event_inner(
        &source,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: request.model.provider.clone(),
            profile_epoch: 1,
        }),
    )
    .expect("profile");
    report_admission(&mut h, &source, &request, 1, Prepared);
    submit(&mut h, &request.agent_id, "next");
    let queued = &h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "next");
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptTerminated(_))),
        0
    );
    report_admission(&mut h, &source, &request, 1, Ready);
    assert_eq!(frames.lock().expect("frames").iter().filter(|frame| matches!(
        peel_inner_event(&frame.frame),
        Some(Event::AgentProviderAttemptExecuteRequested(execute)) if execute.prompt.agent_prompt_id == request.agent_prompt_id
    )).count(), 1);
    h.shutdown().expect("shutdown");
}

#[test]
fn deferred_failure_does_not_block_supersession_of_lost_retry() {
    let temp = TempDir::new().expect("temp");
    let mut h = quiet_provider_harness(temp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let model: tau_proto::ModelId = "test/model".into();
    let info = h.provider_runtime.model_info[&model].clone();
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("initial".into()))
        .expect("dispatch");
    let first = read_nth_prompt_created(&h, 0);
    let old = h.provider_runtime.pending_prompts[&first.agent_prompt_id].clone();
    intercept(
        &mut h,
        tau_proto::EventName::AGENT_USER_INTERACTION_RECORDED,
    );
    submit(&mut h, &first.agent_id, "during failure");
    fail_transport(&mut h, first.agent_id.clone(), &first.agent_prompt_id);
    h.handle_disconnect(&old);
    pass(&mut h);
    connect_ready_configured_extension(
        &mut h,
        "replacement",
        "replacement",
        tau_proto::ClientKind::Provider,
    );
    let source = crate::test_connection_id("replacement");
    h.publish_provider_models_update(
        &source,
        crate::test_extension_name("replacement"),
        tau_proto::ProviderModelsDeclared { models: vec![info] },
    );
    make_retry_due(&mut h, &cid);
    let retry = read_nth_prompt_created(&h, 1);
    h.handle_disconnect(&source);
    submit(&mut h, &first.agent_id, "after loss");
    pass(&mut h);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentPromptTerminated(term)
        if term.agent_prompt_id == retry.agent_prompt_id && term.reason == tau_proto::AgentPromptTerminationReason::Stale)),
        1
    );
    h.shutdown().expect("shutdown");
}
