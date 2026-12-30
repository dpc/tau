//! Retry aliases end when the successor checkpoint is claimed.
use super::*;

fn cancel(h: &mut Harness, cid: &AgentId, target: Option<AgentPromptId>) {
    h.handle_cancel_prompt(
        crate::harness::harness_connection_id(),
        &tau_proto::UiCancelPrompt {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(durable_agent_id_for_conversation(h, cid)),
            agent_prompt_id: target,
        },
    );
}

#[test]
fn stale_cancel_preserves_retry_and_escape_after_dispatch() {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, _) = parked_retry_fixture(temp.path());
    let retry = &h.prompt_coordination.provider_admission.retries[&cid];
    let next = retry.failed.retry.successor_agent_prompt_id.clone();
    let due = retry.due;
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .dispatch
        .pending_prompts
        .push_back(PendingPrompt::human_ui("queued".into()));
    targeted_cancel::reject_stale(&mut h, &cid, test_agent_prompt_id("previous"));
    assert!(
        h.prompt_coordination
            .provider_admission
            .deadlines
            .contains(&(due, cid.clone()))
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .len(),
        1
    );
    make_retry_due(&mut h, &cid);
    assert_eq!(read_nth_prompt_created(&h, 1).agent_prompt_id, next);
    cancel(&mut h, &cid, None);
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptTerminated(t) if t.agent_prompt_id == next)
        ),
        1
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn unclaimed_retry_accepts_either_alias() {
    for successor in [false, true] {
        let temp = TempDir::new().expect("temp");
        let (mut h, cid, failed) = parked_retry_fixture(temp.path());
        let target = if successor {
            h.prompt_coordination.provider_admission.retries[&cid]
                .failed
                .retry
                .successor_agent_prompt_id
                .clone()
        } else {
            failed.clone()
        };
        cancel(&mut h, &cid, Some(target));
        h.process_provider_retry_deadlines(Instant::now() + Duration::from_secs(3600));
        assert_eq!(
            event_log_count(
                &h,
                |e| matches!(e, Event::AgentPromptTerminated(t) if t.agent_prompt_id == failed)
            ),
            1
        );
        assert_eq!(
            event_log_count(&h, |e| matches!(e, Event::AgentPromptCreated(_))),
            1
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn claimed_retry_rejects_predecessor_and_dispatches_once() {
    for site in [FailureSite::Initial, FailureSite::OutputLength] {
        check_checkpoint(site, Target::Failed);
    }
}

#[test]
fn claimed_output_length_retry_defers_escape_until_commit() {
    check_checkpoint(FailureSite::OutputLength, Target::Escape);
}

#[test]
fn claimed_retry_cancels_exact_successor_before_delivery() {
    for site in [FailureSite::Initial, FailureSite::OutputLength] {
        check_checkpoint(site, Target::Successor);
    }
}

enum Target {
    Failed,
    Successor,
    Escape,
}

fn check_checkpoint(site: FailureSite, target: Target) {
    let temp = TempDir::new().expect("temp");
    let (mut h, cid, failed) = parked_retry_fixture_for(temp.path(), site);
    let next = h.prompt_coordination.provider_admission.retries[&cid]
        .failed
        .retry
        .successor_agent_prompt_id
        .clone();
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
    make_retry_due(&mut h, &cid);
    assert!(
        matches!(&h.agent_runtime.agent_registry.agents[&cid].dispatch.activation_dispatch,
        ActivationDispatchState::AwaitingCheckpoint { agent_prompt_id, .. } if agent_prompt_id == &next)
    );
    let should_cancel = !matches!(target, Target::Failed);
    if should_cancel {
        cancel(
            &mut h,
            &cid,
            matches!(target, Target::Successor).then(|| next.clone()),
        );
        let pending = h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .as_ref()
            .expect("wait for checkpoint");
        assert!(pending.agent_prompt_id.is_none());
    } else {
        targeted_cancel::reject_stale(&mut h, &cid, failed.clone());
    }
    h.handle_extension_event(
        "checkpoint-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("checkpoint");
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentInferenceDispatchStarted(s) if s.agent_prompt_id == next)
        ),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::UiCancelPrompt(_))),
        0
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::ProviderResponseFinished(r) if r.agent_prompt_id == failed)
        ),
        0
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptCreated(p) if p.agent_prompt_id == next)
        ),
        usize::from(!should_cancel)
    );
    assert_eq!(
        event_log_count(&h, |e| match e {
            Event::AgentPromptTerminated(t) => t.agent_prompt_id == next,
            Event::ProviderResponseFinished(r) => r.agent_prompt_id == next,
            _ => false,
        }),
        usize::from(should_cancel)
    );
    if should_cancel {
        assert_eq!(
            event_log_count(&h, |event| match (site, event) {
                (FailureSite::Initial, Event::AgentPromptTerminated(t)) =>
                    t.agent_prompt_id == next
                        && t.reason == tau_proto::AgentPromptTerminationReason::Canceled,
                (FailureSite::OutputLength, Event::ProviderResponseFinished(r)) =>
                    r.agent_prompt_id == next
                        && matches!(
                            r.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                                outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                                ..
                            }
                        ),
                _ => false,
            }),
            1
        );
    }
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_cancel
            .is_none()
    );
    h.shutdown().expect("shutdown");
}
