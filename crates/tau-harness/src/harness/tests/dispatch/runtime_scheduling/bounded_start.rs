//! SPEC-start-agent-requests. One explicit parent, one child, five
//! independently intercepted commits. No provider response or tool parent.

use tau_proto::{AgentStartFailure as Failure, EventName as Name};

use super::*;

const PHASES: [(Name, StartPhase); 5] = [
    (Name::AGENT_START_ACCEPTED, StartPhase::AwaitAcceptedCommit),
    (Name::AGENT_STARTED, StartPhase::AwaitStartedCommit),
    (Name::SESSION_AGENT_LOADED, StartPhase::AwaitLoadedCommit),
    (Name::AGENT_PROMPT_SUBMITTED, StartPhase::AwaitPromptCommit),
    (
        Name::AGENT_INFERENCE_DISPATCH_STARTED,
        StartPhase::AwaitDispatchCommit,
    ),
];

fn pass(h: &mut Harness) {
    h.handle_extension_event(
        "startup",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass");
}

#[test]
fn bounded_startup_phase_ownership() {
    for cut in 0..=PHASES.len() {
        for reason in [Failure::Canceled, Failure::CreationWorker] {
            run(cut, reason);
        }
    }
}

fn run(cut: usize, reason: Failure) {
    let trace = (cut, reason);
    let td = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let source = crate::test_connection_id(HARNESS_CONNECTION_ID);
    let cid = ensure_test_user_agent(&mut h);
    let parent = h.ensure_agent_id_for_agent(&cid).expect("parent");
    let mut request = ext_query("bounded");
    request.parent_agent = Some(parent.clone());

    // Parent authority for a typed start is a loaded stable ID, not
    // ownership by a specific runtime. Probe either side of replacement.
    if reason == Failure::CreationWorker && cut < PHASES.len() {
        h.remove_agent_expected(&cid);
        assert!(
            h.prepare_start_agent_request(&source, request.clone())
                .is_err(),
            "{trace:?}"
        );
        crate::harness::tests::history_reader::reload_runtime_with_incarnation(
            &mut h, &parent, 999,
        );
    }
    let _sink = connect_test_tool(&mut h, "startup");
    h.handle_extension_event(
        "startup",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: PHASES
                .into_iter()
                .map(|(name, _)| EventSelector::Exact(name))
                .collect(),
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    h.handle_start_agent_request(&source, request)
        .expect("start");
    let (&start_id, op) = h
        .agent_runtime
        .agent_registry
        .start_coordinator
        .operations
        .iter()
        .next()
        .expect("parked");
    let child = op.pending.cid.clone();
    let owner_epoch = op.persistence_owner_epoch.expect("owner");
    let won = cut == PHASES.len();
    for (i, (expected_event, expected_phase)) in PHASES.into_iter().enumerate() {
        let event = h
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .expect("parked phase")
            .event
            .clone();
        assert_eq!(event.name(), expected_event, "{trace:?} step {i}");
        let op = &h.agent_runtime.agent_registry.start_coordinator.operations[&start_id];
        assert_eq!(op.phase, expected_phase, "{trace:?}");
        // Same ID and owner epoch but not the installed writer generation.
        assert_eq!(
            op.persistence_generation.is_some(),
            i >= 2,
            "{trace:?} step {i}"
        );
        if let Some(generation) = op.persistence_generation {
            h.fail_start_operations_for_persistence([StartPersistenceFailureScope::Agent {
                agent_id: child.clone(),
                owner_epoch,
                generation: generation.wrapping_sub(1),
            }]);
            assert_eq!(
                h.agent_runtime
                    .agent_registry
                    .start_coordinator
                    .agents
                    .get(&child),
                Some(&start_id),
                "{trace:?}"
            );
        }
        let owner = StartPhaseOwner {
            start_id,
            expected_phase,
            expected_event,
        };
        // Inject replacement at the runtime boundary while acceptance is
        // parked. A real membership publication would queue behind it.
        if i == 0 && won && reason == Failure::CreationWorker {
            let original = h.agent_runtime.agent_registry.agents[&parent]
                .identity
                .runtime_incarnation;
            let next = h.mint_agent_runtime_incarnation();
            crate::harness::tests::history_reader::reload_runtime_with_incarnation(
                &mut h, &parent, next,
            );
            assert_ne!(
                h.agent_runtime.agent_registry.agents[&parent]
                    .identity
                    .runtime_incarnation,
                original
            );
        }
        // Once creation commits the child's ancestry is immutable.
        // Retire the original parent while membership is still parked.
        if i == 2 && reason == Failure::Canceled {
            h.remove_agent_expected(&cid);
        }
        if i == cut {
            interrupt(&mut h, reason, owner_epoch, false);
        }
        // After interruption even a late pass cannot publish the fact.
        pass(&mut h);
        // Inject delayed duplicate outcomes directly at the coordinator
        // seam, including when the same operation still owns the NEXT phase.
        assert!(
            h.commit_start_phase(owner.clone(), &event, None).is_none(),
            "{trace:?} step {i}"
        );
        h.reject_start_phase(owner, Failure::Canceled);
        if i < cut && i + 1 < PHASES.len() {
            assert_eq!(
                h.agent_runtime
                    .agent_registry
                    .start_coordinator
                    .operations
                    .get(&start_id)
                    .map(|op| op.phase),
                Some(PHASES[i + 1].1),
                "{trace:?} stale outcome at step {i}"
            );
        }
        if i == cut {
            break;
        }
    }
    interrupt(&mut h, reason, owner_epoch, true);
    for _ in 0..2 {
        h.retry_retained_start_terminals();
        h.drain_deferred_publishes();
        h.drain_publish_idle_dispatches();
    }

    let registry = &h.agent_runtime.agent_registry;
    if cut >= 2 && reason == Failure::Canceled {
        assert!(!registry.agent_routes.contains_key(&parent), "{trace:?}");
    }
    let coordinator = &registry.start_coordinator;
    assert!(
        coordinator.operations.is_empty()
            && coordinator.agents.is_empty()
            && coordinator.requests.is_empty()
            && coordinator.retained_bytes == 0,
        "{trace:?}"
    );
    assert_eq!(registry.agent_routes.contains_key(&child), won, "{trace:?}");
    assert_eq!(registry.agents.contains_key(&child), won, "{trace:?}");
    assert_eq!(registry.session_loaded.contains(&child), won, "{trace:?}");

    let mut facts = Vec::new();
    let mut failures = Vec::new();
    let mut errors = 0;
    let mut prompts = 0;
    for event in event_log_events(&h) {
        match &event {
            Event::StartAgentAccepted(a) if a.query_id == "bounded" => {
                assert_eq!((a.start_id, &a.agent_id), (start_id, &child), "{trace:?}");
            }
            Event::AgentStarted(a) if a.agent_id == child => {
                assert_eq!(a.parent_agent.as_ref(), Some(&parent), "{trace:?}")
            }
            Event::SessionAgentLoaded(a) if a.agent_id == child => (),
            Event::AgentPromptSubmitted(a) if a.agent_id == child => (),
            Event::AgentInferenceDispatchStarted(a) if a.agent_id == child => (),
            Event::AgentStartFailed(a) => {
                assert_eq!((a.start_id, &a.agent_id), (start_id, &child), "{trace:?}");
                failures.push((a.phase, a.reason));
                continue;
            }
            Event::StartAgentResult(a) if a.query_id == "bounded" => {
                assert!(a.error.is_some(), "{trace:?}");
                errors += 1;
                continue;
            }
            Event::AgentPromptCreated(a) if a.agent_id == child => {
                prompts += 1;
                continue;
            }
            _ => continue,
        }
        facts.push(event.name());
    }
    assert_eq!(
        facts,
        PHASES
            .into_iter()
            .take(cut)
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        "{trace:?}"
    );
    use tau_proto::AgentStartPhase::*;
    let expected = match cut {
        1 => Some(AgentStarted),
        2 => Some(SessionAgentLoaded),
        3 => Some(AgentPromptSubmitted),
        4 => Some(AgentInferenceDispatchStarted),
        _ => None,
    }
    .map(|phase| (phase, reason));
    assert_eq!(failures, expected.as_slice(), "{trace:?}");
    assert_eq!(
        (errors, prompts),
        (usize::from(!won), usize::from(won)),
        "{trace:?}"
    );
}

fn interrupt(h: &mut Harness, reason: Failure, owner_epoch: u64, late: bool) {
    if reason == Failure::Canceled {
        let result = h.cancel_start_agent_request("bounded", &"bounded-cancel".into(), false);
        assert_eq!(result.is_err(), late);
    } else {
        h.fail_start_operations_for_persistence([StartPersistenceFailureScope::OwnerExit {
            owner_epoch,
        }]);
    }
}
