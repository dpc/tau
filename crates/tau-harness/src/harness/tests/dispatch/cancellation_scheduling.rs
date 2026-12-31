use super::*;

mod bounded;

fn intercept_cancellation(h: &mut Harness, event: tau_proto::EventName) {
    let _sink = connect_test_tool(h, "cancel-interceptor");
    h.handle_extension_event(
        "cancel-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(event)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register cancellation interceptor");
}

fn reply(h: &mut Harness, action: InterceptAction) {
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.handle_extension_event(
        "cancel-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
    )
    .expect("reply to cancellation intercept");
}

/// Only expiry owns an irrevocable request for the accepted target.
#[test]
fn cancellation_schedule_expiry_survives_drop_and_redirection() {
    let target: ToolCallId = "scheduled".into();
    let other: ToolCallId = "other".into();
    let redirect = Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
        target_call_id: other.clone(),
    });
    for action in [
        InterceptAction::Drop,
        InterceptAction::Pass(Some(Box::new(redirect.clone()))),
    ] {
        let (_td, mut h) = setup_routed_test_tool_calls(&["scheduled", "other"], "slow");
        let owner = h.tool_routing.tool_runtime.tool_agents[&target].clone();
        let foreign = AgentId::parse("foreign").expect("agent");
        h.tool_routing
            .tool_runtime
            .tool_agents
            .insert(other.clone(), foreign.clone());
        let call = AgentToolCall {
            call_ref: None,
            id: "schedule-cancel".into(),
            name: ToolName::new("cancel"),
            tool_type: tau_proto::ToolType::Function,
            arguments: CborValue::Map(Vec::new()),
        };
        seed_assistant_tool_round(&mut h, &owner, &[(call.id.as_str(), "cancel")]);
        h.ensure_harness_owned_tool_tracking(&owner, &call, &call.name);
        intercept_cancellation(&mut h, tau_proto::EventName::TOOL_CANCEL_REQUEST);
        h.schedule_tool_cancellation_for(&owner, &call, call.name.clone(), target.clone(), 0)
            .expect("schedule");
        assert_eq!(tool_result_count(&h, call.id.as_str()), 1);
        h.process_tool_cancellation_deadlines(Instant::now());
        assert_eq!(effective_requests(&h, &target), 0);
        reply(&mut h, action);
        assert_eq!(effective_requests(&h, &target), 1);
        assert_eq!(effective_requests(&h, &other), 0);
        assert_eq!(
            h.enqueue_tool_cancellation(&owner, None, target.clone(), 0, None),
            Err("cancellation-already-requested".to_owned())
        );
        h.process_tool_cancellation_deadlines(Instant::now());
        assert_eq!(effective_requests(&h, &target), 1);

        // Lifecycle requests still use ordinary interception.
        h.publish_event(
            Some(crate::harness::harness_connection_id()),
            redirect.clone(),
        );
        reply(&mut h, InterceptAction::Drop);
        assert_eq!(effective_requests(&h, &other), 0);
        h.enqueue_tool_cancellation(&foreign, None, other.clone(), 60, None)
            .expect("foreign call remains live and cancellable");
        h.shutdown().expect("shutdown");
    }
}

/// Replace a sibling's timer synchronously during dispatch of the first expiry.
struct ReplaceSibling(AgentId);

impl crate::InternalToolHandler for ReplaceSibling {
    fn tool_specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn handles(&self, _: &ToolName) -> bool {
        false
    }

    fn handle_event(
        &self,
        host: &mut crate::InternalToolHost<'_>,
        event: &Event,
    ) -> Result<(), HarnessError> {
        if matches!(event, Event::ToolCancelRequest(request) if request.target_call_id.as_str() == "first")
        {
            host.publish_tool_cancel_request_for(&self.0, None, "second".into())
                .expect("replace sibling schedule");
        }
        Ok(())
    }
}

#[test]
fn cancellation_schedule_reentrant_replacement_supersedes_due_snapshot() {
    let (_td, mut h) = setup_routed_test_tool_calls(&["first", "second"], "slow");
    let first: ToolCallId = "first".into();
    let second: ToolCallId = "second".into();
    let owner = h.tool_routing.tool_runtime.tool_agents[&first].clone();
    // The reentrant zero-delay replacement can share this same clock
    // tick too. Only its revision distinguishes it from the stale entry.
    let deadline = Instant::now();
    h.tool_routing
        .tool_runtime
        .cancellation
        .fixed_acceptance_time = Some(deadline);
    for target in [&first, &second] {
        h.enqueue_tool_cancellation(&owner, None, target.clone(), 0, None)
            .expect("initial schedule");
    }
    assert_eq!(h.next_tool_cancellation_deadline(), Some(deadline));
    intercept_cancellation(&mut h, tau_proto::EventName::TOOL_CANCELLATION_SCHEDULED);
    h.tool_routing
        .internal_tool_handlers
        .push(Arc::new(ReplaceSibling(owner.clone())));
    h.process_tool_cancellation_deadlines(deadline);
    h.tool_routing
        .tool_runtime
        .cancellation
        .fixed_acceptance_time = None;
    assert_eq!(effective_requests(&h, &first), 1);
    assert!(h.runtime_io.publication.pending_intercept.is_some());

    // A queued request would be hidden behind interception. Prove the
    // replacement is still retractable before releasing either publication.
    let before = Instant::now();
    h.enqueue_tool_cancellation(&owner, None, second.clone(), 60, None)
        .expect("stale snapshot must not consume the replacement");
    reply(&mut h, InterceptAction::Pass(None));
    reply(&mut h, InterceptAction::Pass(None));
    let latest = h.next_tool_cancellation_deadline().expect("latest armed");
    assert!(before + Duration::from_secs(60) <= latest);
    h.process_tool_cancellation_deadlines(latest - Duration::from_nanos(1));
    assert_eq!(effective_requests(&h, &second), 0);
    h.process_tool_cancellation_deadlines(latest);
    h.process_tool_cancellation_deadlines(latest);
    assert_eq!(effective_requests(&h, &second), 1);
    h.shutdown().expect("shutdown");
}

/// Count effective requests independently of informative updates and terminals.
fn effective_requests(h: &Harness, target: &ToolCallId) -> usize {
    event_log_count(
        h,
        |event| matches!(event, Event::ToolCancelRequest(request) if &request.target_call_id == target),
    )
}

/// Interception may delay acknowledgment and arming, not acceptance. Until the
/// informative fact commits, zero cannot bypass publication ordering.
#[test]
fn cancellation_schedule_success_waits_for_informational_commit() {
    let (_td, mut h) = setup_routed_test_tool_call("publication-target", "slow");
    let target: ToolCallId = "publication-target".into();
    let owner = h.tool_routing.tool_runtime.tool_agents[&target].clone();
    let call = AgentToolCall {
        call_ref: None,
        id: "schedule-cancel".into(),
        name: ToolName::new("cancel"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(Vec::new()),
    };
    seed_assistant_tool_round(&mut h, &owner, &[(call.id.as_str(), "cancel")]);
    h.ensure_harness_owned_tool_tracking(&owner, &call, &call.name);
    let _interceptor = connect_test_tool(&mut h, "schedule-interceptor");
    h.handle_extension_event(
        "schedule-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::TOOL_CANCELLATION_SCHEDULED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("interceptor");
    h.schedule_tool_cancellation_for(&owner, &call, call.name.clone(), target.clone(), 0)
        .expect("enqueue");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    assert!(h.next_tool_cancellation_deadline().is_none());
    assert_eq!(tool_result_count(&h, call.id.as_str()), 0);
    h.process_tool_cancellation_deadlines(Instant::now() + Duration::from_secs(60));
    assert_eq!(effective_requests(&h, &target), 0);
    h.handle_extension_event(
        "schedule-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit information");
    assert_eq!(tool_result_count(&h, call.id.as_str()), 1);
    assert!(event_log_contains_any_source(&h, |event| matches!(
        event,
        Event::ToolResult(result)
            if result.call_id == call.id
                && result.result == CborValue::Null
                && result.display.as_ref().is_some_and(|display| {
                    display.status == tau_proto::ToolUseStatus::Success
                        && display.args == target.as_str()
                })
    )));
    assert_eq!(effective_requests(&h, &target), 0);
    h.process_tool_cancellation_deadlines(Instant::now());
    assert_eq!(effective_requests(&h, &target), 1);
    let events = event_log_events(&h);
    let info = events
        .iter()
        .position(|event| matches!(event, Event::ToolCancellationScheduled(_)))
        .expect("info");
    let effective = events
        .iter()
        .position(|event| matches!(event, Event::ToolCancelRequest(_)))
        .expect("request");
    assert!(info < effective);
    h.shutdown().expect("shutdown");
}

/// An accepted replacement supersedes an older timer even while information is
/// intercepted. Stale information cannot arm an older accepted generation.
#[test]
fn cancellation_schedule_pending_information_supersedes_old_deadline() {
    let (_td, mut h) = setup_routed_test_tool_call("replacement-race", "slow");
    let target: ToolCallId = "replacement-race".into();
    let owner = h.tool_routing.tool_runtime.tool_agents[&target].clone();
    h.enqueue_tool_cancellation(&owner, None, target.clone(), 10, None)
        .expect("old schedule");
    let old_deadline = h.next_tool_cancellation_deadline().expect("old timer");
    let _sink = connect_test_tool(&mut h, "schedule-pause");
    h.handle_extension_event(
        "schedule-pause",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::TOOL_CANCELLATION_SCHEDULED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("interceptor");
    h.enqueue_tool_cancellation(&owner, None, target.clone(), 0, None)
        .expect("first replacement");
    let before_latest = Instant::now();
    h.enqueue_tool_cancellation(&owner, None, target.clone(), 60, None)
        .expect("latest replacement");
    let after_latest = Instant::now();
    h.process_tool_cancellation_deadlines(old_deadline);
    assert_eq!(
        effective_requests(&h, &target),
        0,
        "accepted update supersedes old deadline"
    );
    for first in [true, false] {
        h.handle_extension_event(
            "schedule-pause",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("commit information");
        if first {
            assert!(
                h.next_tool_cancellation_deadline().is_none(),
                "stale fact cannot arm a timer"
            );
        }
    }
    let deadline = h.next_tool_cancellation_deadline().expect("latest armed");
    assert!(before_latest + Duration::from_secs(60) <= deadline);
    assert!(
        deadline <= after_latest + Duration::from_secs(60),
        "publication delay must not reset acceptance time"
    );
    h.process_tool_cancellation_deadlines(old_deadline);
    assert_eq!(effective_requests(&h, &target), 0);
    h.shutdown().expect("shutdown");
}

/// A producer terminal arriving during information publication cannot turn an
/// accepted update into a failure or revive a retired invocation.
#[test]
fn cancellation_schedule_terminal_during_information_keeps_acceptance_truthful() {
    let (_td, mut h) = setup_routed_test_tool_call("terminal-race", "slow");
    let target: ToolCallId = "terminal-race".into();
    let owner = h.tool_routing.tool_runtime.tool_agents[&target].clone();
    let call = AgentToolCall {
        call_ref: None,
        id: "terminal-race-cancel".into(),
        name: ToolName::new("cancel"),
        tool_type: tau_proto::ToolType::Function,
        arguments: CborValue::Map(Vec::new()),
    };
    seed_assistant_tool_round(&mut h, &owner, &[(call.id.as_str(), "cancel")]);
    h.ensure_harness_owned_tool_tracking(&owner, &call, &call.name);
    let _sink = connect_test_tool(&mut h, "terminal-schedule-pause");
    h.handle_extension_event(
        "terminal-schedule-pause",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::TOOL_CANCELLATION_SCHEDULED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("interceptor");
    h.schedule_tool_cancellation_for(&owner, &call, call.name.clone(), target.clone(), 0)
        .expect("accepted update");
    h.handle_extension_event(
        "conn-owner",
        TestProtocolItem::Event(Event::ToolResultReported(final_tool_result(
            target.as_str(),
            "slow",
            "finished",
        ))),
    )
    .expect("producer completion");
    h.handle_extension_event(
        "terminal-schedule-pause",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("information commits");
    h.process_tool_cancellation_deadlines(Instant::now());
    assert_eq!(
        tool_result_count(&h, call.id.as_str()),
        1,
        "accepted cancel succeeds"
    );
    assert_eq!(
        tool_result_count(&h, target.as_str()),
        1,
        "actual producer result wins"
    );
    assert_eq!(effective_requests(&h, &target), 0);
    assert!(h.next_tool_cancellation_deadline().is_none());
    h.shutdown().expect("shutdown");
}

/// Replacing deadlines in both directions must not leave a stale timer or claim
/// that requesting cancellation completed the actual invocation.
#[test]
fn cancellation_schedule_latest_wins_and_expiry_preserves_terminal_authority() {
    let (_td, mut h) = setup_routed_test_tool_call("scheduled", "slow");
    let target: ToolCallId = "scheduled".into();
    let owner = h.tool_routing.tool_runtime.tool_agents[&target].clone();
    h.enqueue_tool_cancellation(&owner, None, target.clone(), 10, None)
        .expect("schedule");
    let first = h.next_tool_cancellation_deadline().expect("first timer");
    h.enqueue_tool_cancellation(&owner, None, target.clone(), 100, None)
        .expect("extend");
    assert!(h.next_tool_cancellation_deadline().expect("replacement") > first);
    h.process_tool_cancellation_deadlines(first);
    assert_eq!(effective_requests(&h, &target), 0);
    h.enqueue_tool_cancellation(&owner, None, target.clone(), 0, None)
        .expect("shorten");
    h.process_tool_cancellation_deadlines(Instant::now());
    assert_eq!(effective_requests(&h, &target), 1);
    assert!(
        h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&target)
    );
    assert_eq!(tool_result_count(&h, target.as_str()), 0);
    assert!(!event_log_contains_any_source(
        &h,
        |event| matches!(event, Event::ToolCancelled(cancelled) if cancelled.call_id == target)
    ));
    assert_eq!(
        h.enqueue_tool_cancellation(&owner, None, target.clone(), 30, None),
        Err("cancellation-already-requested".to_owned())
    );
    h.process_tool_cancellation_deadlines(first + Duration::from_secs(1000));
    assert_eq!(effective_requests(&h, &target), 1);
    let facts: Vec<_> = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ToolCancellationScheduled(event) if event.target_call_id == target => {
                Some(event)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        facts.iter().map(|fact| fact.timeout).collect::<Vec<_>>(),
        vec![10, 100, 0]
    );
    assert!(
        facts
            .windows(2)
            .all(|pair| pair[0].revision < pair[1].revision)
    );
    // Natural completion may still win after a cooperative request.
    h.handle_extension_event(
        "conn-owner",
        TestProtocolItem::Event(Event::ToolResultReported(final_tool_result(
            target.as_str(),
            "slow",
            "finished naturally",
        ))),
    )
    .expect("actual producer terminal");
    assert_eq!(tool_result_count(&h, target.as_str()), 1);
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&target)
    );
    assert!(h.next_tool_cancellation_deadline().is_none());
    h.shutdown().expect("shutdown");
}

/// Capability and ownership failures produce no schedule fact or effective
/// request; completed work cannot acquire another live timer.
#[test]
fn cancellation_schedule_rejects_noncapable_foreign_and_completed_calls() {
    let (_td, mut h) = setup_routed_test_tool_call("scoped", "slow");
    let target: ToolCallId = "scoped".into();
    let owner = h.tool_routing.tool_runtime.tool_agents[&target].clone();
    let foreign = AgentId::parse("foreign").expect("agent");
    h.tool_routing
        .tool_runtime
        .pending_tools
        .get_mut(&target)
        .expect("tool")
        .cancellable = false;
    assert_eq!(
        h.enqueue_tool_cancellation(&owner, None, target.clone(), 0, None),
        Err("tool-not-cancellable".to_owned())
    );
    assert_eq!(
        h.enqueue_tool_cancellation(&foreign, None, target.clone(), 0, None),
        Err("unknown-tool-call".to_owned())
    );
    assert_eq!(
        event_log_count(&h, |event| matches!(
            event,
            Event::ToolCancellationScheduled(_)
        )),
        0
    );
    assert_eq!(effective_requests(&h, &target), 0);
    h.handle_extension_event(
        "conn-owner",
        TestProtocolItem::Event(Event::ToolResultReported(final_tool_result(
            target.as_str(),
            "slow",
            "done",
        ))),
    )
    .expect("producer terminal");
    assert_eq!(
        h.enqueue_tool_cancellation(&owner, None, target.clone(), 0, None),
        Err("tool-already-completed".to_owned())
    );
    assert_eq!(
        h.enqueue_tool_cancellation(&foreign, None, target, 0, None),
        Err("unknown-tool-call".to_owned())
    );
    h.shutdown().expect("shutdown");
}

/// Registry replacement cannot change an existing invocation's capability.
/// Completion before expiry retires its timer without requesting cancellation.
#[test]
fn cancellation_schedule_freezes_capability_and_terminal_retires_deadline() {
    let (_td, mut h) = setup_routed_test_tool_call("frozen", "slow");
    let target: ToolCallId = "frozen".into();
    let owner = h.tool_routing.tool_runtime.tool_agents[&target].clone();
    let mut replacement = shared_test_tool_spec("slow");
    replacement.cancellable = false;
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("conn-owner"), replacement);
    h.enqueue_tool_cancellation(&owner, None, target.clone(), 60, None)
        .expect("frozen capability");
    let deadline = h.next_tool_cancellation_deadline().expect("timer");
    h.handle_extension_event(
        "conn-owner",
        TestProtocolItem::Event(Event::ToolResultReported(final_tool_result(
            target.as_str(),
            "slow",
            "done",
        ))),
    )
    .expect("producer terminal");
    h.process_tool_cancellation_deadlines(deadline);
    assert_eq!(effective_requests(&h, &target), 0);
    assert_eq!(tool_result_count(&h, target.as_str()), 1);
    assert!(h.next_tool_cancellation_deadline().is_none());
    h.shutdown().expect("shutdown");
}

/// An old informative event has no live admission custody and cannot arm a
/// timer. Peers cannot author it, and it is excluded from durable history.
#[test]
fn cancellation_schedule_information_has_no_replay_or_peer_authority() {
    let (_td, mut h) = setup_routed_test_tool_call("live-only", "slow");
    let target: ToolCallId = "live-only".into();
    let info = tau_proto::ToolCancellationScheduled {
        target_call_id: target.clone(),
        revision: 999,
        timeout: 0,
    };
    let event = Event::ToolCancellationScheduled(info.clone());
    assert!(!event.defaults_to_persist());
    assert!(Harness::is_peer_forbidden_harness_fact(&event));
    h.commit_tool_cancellation_schedule(&info);
    h.process_tool_cancellation_deadlines(Instant::now());
    assert!(h.next_tool_cancellation_deadline().is_none());
    assert_eq!(effective_requests(&h, &target), 0);
    h.shutdown().expect("shutdown");
}
