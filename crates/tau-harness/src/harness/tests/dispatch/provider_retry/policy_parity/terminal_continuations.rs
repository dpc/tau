//! Successful terminal continuations need fresh, single-use provider admission.

use super::*;

/// Reproduce a status-capable agent's first successful answer being challenged:
/// both synchronous and intercepted completion must prepare a fresh successor,
/// rather than treating the consumed initial grant as ready capacity.
#[test]
fn final_status_challenge_gets_fresh_provider_admission() {
    for delayed in [false, true] {
        assert_terminal_continuation_admission(true, delayed);
    }
}

/// A provider-requested continuation shares the terminal handoff with status
/// challenges and must preserve one outer turn while obtaining its own grant.
#[test]
fn nonterminal_response_gets_fresh_provider_admission() {
    for delayed in [false, true] {
        assert_terminal_continuation_admission(false, delayed);
    }
}

/// Drive real report intake, optional terminal interception, and provider
/// delivery; finish the successor to check the settled externally visible
/// state.
fn assert_terminal_continuation_admission(status_challenge: bool, delayed: bool) {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    if status_challenge {
        f.h.install_internal_tool_handlers(vec![Arc::new(RejectingStatusTool)]);
    }
    let cid = f.ordinary();
    if status_challenge {
        f.h.report_agent_work_status(
            &cid,
            crate::WorkStatusReport::new(
                tau_proto::AgentWorkStatusPhase::Working,
                "Exercise final status admission".to_owned(),
            )
            .expect("valid Working report"),
        )
        .expect("accept Working");
    }
    let first = f.request(&cid);
    f.admit(&first);
    let prompt = f.executions(&cid).pop().expect("initial execution");
    let mut response = standalone_compaction_success_response(&prompt, "initial answer");
    if !status_challenge {
        response.stop_reason = tau_proto::ProviderStopReason::Continue;
    }
    if delayed {
        connect_test_tool(&mut f.h, "continuation-interceptor");
        f.h.handle_extension_event(
            "continuation-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_RESPONSE_FINISHED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept terminal");
    }
    f.h.handle_extension_event_inner(
        &f.source,
        Event::ProviderResponseFinishedReported(response.clone().into()),
    )
    .expect("initial terminal");
    if delayed {
        assert!(f.h.runtime_io.publication.pending_intercept.is_some());
        assert_eq!(preparations(&f, &cid).len(), 1);
        f.h.handle_extension_event(
            "continuation-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release terminal");
    }
    let prepared = preparations(&f, &cid);
    assert_eq!(prepared.len(), 2, "continuation needs a fresh Prepare");
    let second = prepared.last().expect("successor").clone();
    assert_ne!(first.admission_id, second.admission_id);
    assert_ne!(first.agent_prompt_id, second.agent_prompt_id);
    assert!(f.released(&first));
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event, Event::ProviderResponseFinished(response)
                if response.agent_prompt_id == first.agent_prompt_id
                    && (response.final_status_disposition
                        == tau_proto::FinalStatusDisposition::Challenged) == status_challenge
        )),
        1
    );
    assert_eq!(f.executions(&cid).len(), 1, "must wait for Ready");
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::AgentOuterTurnFinished(_)
        )),
        0
    );
    f.admit(&second);
    assert_eq!(f.executions(&cid).len(), 2);
    assert!(
        f.frames
            .lock()
            .expect("frames")
            .iter()
            .any(|frame| matches!(
                peel_inner_event(&frame.frame),
                Some(Event::AgentProviderAttemptExecuteRequested(execute))
                    if execute.admission_id == second.admission_id
                        && execute.prompt.agent_prompt_id == second.agent_prompt_id
            ))
    );
    // A duplicate late report for the old prompt must not retire the successor.
    f.h.handle_extension_event_inner(
        &f.source,
        Event::ProviderResponseFinishedReported(response.into()),
    )
    .expect("late terminal");
    assert!(!f.released(&second));
    assert_eq!(preparations(&f, &cid).len(), 2);
    if status_challenge {
        f.h.report_agent_work_status(
            &cid,
            crate::WorkStatusReport::new(
                tau_proto::AgentWorkStatusPhase::Done,
                "finished".to_owned(),
            )
            .expect("status"),
        )
        .expect("report Done");
    }
    f.succeed(&cid);
    if delayed {
        f.h.handle_extension_event(
            "continuation-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release successor terminal");
    }
    assert!(matches!(
        f.h.agent_runtime.agent_registry.agents[&cid]
            .turn
            .turn_state,
        AgentTurnState::Idle
    ));
    assert_eq!(f.executions(&cid).len(), 2);
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::AgentOuterTurnStarted(_)
        )),
        1
    );
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event,
            Event::AgentOuterTurnFinished(_)
        )),
        1
    );
    assert_eq!(
        event_log_count(&f.h, |event| matches!(
            event, Event::ProviderResponseFinished(response)
                if response.stop_reason == tau_proto::ProviderStopReason::Error
        )),
        0
    );
    for prompt_id in [&first.agent_prompt_id, &second.agent_prompt_id] {
        assert_eq!(
            event_log_count(&f.h, |event| matches!(
                event, Event::AgentPromptStarted(started)
                    if &started.agent_prompt_id == prompt_id
            )),
            1
        );
        assert_eq!(
            event_log_count(&f.h, |event| matches!(
                event, Event::ProviderResponseFinished(response)
                    if &response.agent_prompt_id == prompt_id
            )),
            1
        );
    }
    assert!(
        !f.h.prompt_coordination
            .provider_admission
            .pending
            .contains_key(&cid)
    );
    assert!(
        !f.h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    f.h.shutdown().expect("shutdown");
}

/// Observe actual content-free provider traffic, not private scheduling state.
pub(super) fn preparations(
    f: &PolicyHarness,
    cid: &AgentId,
) -> Vec<tau_proto::ProviderAttemptPreparation> {
    let agent_id = durable_agent_id_for_conversation(&f.h, cid);
    f.frames
        .lock()
        .expect("frames")
        .iter()
        .filter_map(|frame| match peel_inner_event(&frame.frame) {
            Some(Event::AgentProviderAttemptPrepareRequested(request))
                if request.agent_id == agent_id =>
            {
                Some(request.clone())
            }
            _ => None,
        })
        .collect()
}
