//! Bridge RPC, main control, and restart against the real session control
//! journal.
use tau_proto::channel_route::*;

use super::*;

mod drafts;
mod facts;
mod handoff;
mod intake;
mod native_retry;
mod outbound;
mod reconciliation;

pub(super) fn direct_spec(name: &str) -> tau_proto::ToolSpec {
    let mut spec = super::dispatch::shared_test_tool_spec(name);
    spec.enabled_by_default = false;
    spec.model_visible_name = Some(spec.name.clone());
    spec.tags.extend(
        [
            tau_proto::ROUTE_BACKING_ONLY_TOOL_TAG,
            tau_proto::DIRECT_MESSAGE_BACKING_TOOL_TAG,
        ]
        .map(tau_proto::ToolTag::new),
    );
    spec.parameters = Some(
        serde_json::json!({"type":"object","required":["recipient_id"],"properties":{
        "recipient_id":{"type":"string"},"message":{"type":"string"},
        "attachments":{"type":"array","items":{"type":"object"}},
        "attachment_mode":{"type":"string","enum":["upload"]},
        "options":{"type":"object","properties":{"reply_to":{"type":"string"}},"additionalProperties":false}
    },"additionalProperties":false}),
    );
    spec
}

pub(super) fn register_route_backing(h: &mut Harness) {
    let mut spec = super::dispatch::shared_test_tool_spec("bridge_send");
    spec.enabled_by_default = false;
    spec.exec_signature = Some("() -> str".into());
    spec.tags.push(tau_proto::ToolTag::new(
        tau_proto::ROUTE_BACKING_ONLY_TOOL_TAG,
    ));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("bridge"), spec);
}

pub(super) fn connect(h: &mut Harness) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let sink =
        connect_ready_configured_extension(h, "bridge", "bridge", tau_proto::ClientKind::Tool);
    h.extensions
        .entries
        .get_mut("bridge")
        .expect("entry")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::MessageBridge);
    sink
}
pub(super) fn rpc(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    operation: ChannelRouteOperation,
) -> ChannelRouteOutcome {
    h.handle_extension_message(
        &crate::test_connection_id("bridge"),
        HarnessInputMessage::ChannelRouteRequest(Box::new(ChannelRouteRequest {
            request_id: "resolve".into(),
            session_id: h.session_runtime.current_session_id.clone(),
            operation,
        })),
    )
    .expect("dispatch");
    sink.lock()
        .expect("sink")
        .drain(..)
        .find_map(|f| match f.frame {
            HarnessOutputMessage::ChannelRouteResult(r) => Some(r.outcome),
            _ => None,
        })
        .expect("correlated private outcome")
}
pub(super) fn control(h: &mut Harness, caller: &AgentId, args: serde_json::Value) -> ToolCallId {
    let call = AgentToolCall {
        call_ref: None,
        id: tau_proto::ObservationId::random().to_string().into(),
        tool_type: tau_proto::ToolType::Function,
        name: ToolName::new("route"),
        arguments: tau_proto::json_to_cbor(&args),
    };
    h.ensure_harness_owned_tool_tracking(caller, &call, &call.name);
    let started = tau_proto::ToolStarted {
        model_visible_name: None,
        call_id: call.id.clone(),
        // The visible name is not the authority for dispatch.
        tool_name: ToolName::new("visible_route_alias"),
        arguments: call.arguments.clone(),
        agent_id: caller.clone(),
        originator: tau_proto::PromptOriginator::User,
        parent_call_id: None,
        invocation_policy: Default::default(),
    };
    assert!(crate::InternalToolHost::new(h).try_handle_channel_route(&started));
    call.id
}

/// Read the live terminal descriptor supplied to the shared tool renderer.
pub(super) fn terminal_display(h: &Harness, call: &ToolCallId) -> tau_proto::ToolUseState {
    event_log_events(h)
        .into_iter()
        .find_map(|event| match event {
            Event::ToolResult(result) if &result.call_id == call => result.display,
            Event::ToolError(error) if &error.call_id == call => error.display,
            _ => None,
        })
        .expect("route terminal display")
}

pub(super) fn resource(main: &AgentId, path: &[&str], lifetime: RouteLifetime) -> RouteResource {
    RouteResource {
        locator: format!("bridge/{}", path.join("/"))
            .parse()
            .expect("locator"),
        scope: NativeScope::new(
            vec!["tenant".into()],
            path.iter().map(|s| s.to_string()).collect(),
            lifetime,
        )
        .expect("scope"),
        ordinary: main.clone(),
    }
}
/// Publish through the route-aware acceptance path, not the ordinary report
/// path.
fn accept(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    resource: &RouteResource,
    connection: &tau_proto::ConnectionId,
    endpoint: &RouteEndpoint,
) -> tau_proto::MessageAcceptanceOutcome {
    publish(h, sink, resource, connection, endpoint, None)
}

fn publish(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    resource: &RouteResource,
    connection: &tau_proto::ConnectionId,
    endpoint: &RouteEndpoint,
    reconciliation: Option<ReconciliationPin>,
) -> tau_proto::MessageAcceptanceOutcome {
    publish_id(
        h,
        sink,
        resource,
        connection,
        endpoint,
        reconciliation,
        tau_proto::MessageFactId::new("native-42"),
    )
}

fn publish_id(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    resource: &RouteResource,
    connection: &tau_proto::ConnectionId,
    endpoint: &RouteEndpoint,
    reconciliation: Option<ReconciliationPin>,
    id: tau_proto::MessageFactId,
) -> tau_proto::MessageAcceptanceOutcome {
    publish_receipt(h, sink, resource, connection, endpoint, reconciliation, id).outcome
}

fn publish_receipt(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    resource: &RouteResource,
    connection: &tau_proto::ConnectionId,
    endpoint: &RouteEndpoint,
    reconciliation: Option<ReconciliationPin>,
    id: tau_proto::MessageFactId,
) -> tau_proto::MessageAcceptanceResult {
    let report = native_report(resource, endpoint, id);
    submit_report(h, sink, connection, endpoint, reconciliation, report)
}

fn native_report(
    resource: &RouteResource,
    endpoint: &RouteEndpoint,
    id: tau_proto::MessageFactId,
) -> tau_proto::MessageDelivered<tau_proto::RawMessagePublisherId> {
    let mut report = tau_proto::MessageDelivered::new(
        tau_proto::RawMessagePublisherId::new("ignored"),
        tau_proto::MessageAgentTarget::new(endpoint.member.agent.as_str()),
        id,
        tau_proto::MessageParty {
            stable_id: "sender-9".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "payload for the worker only",
    );
    report.source_locator = Some(resource.locator.clone());
    report.delivery_delay = Some(Duration::MAX);
    report
}

fn submit_report(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    connection: &tau_proto::ConnectionId,
    endpoint: &RouteEndpoint,
    reconciliation: Option<ReconciliationPin>,
    report: tau_proto::MessageDelivered<tau_proto::RawMessagePublisherId>,
) -> tau_proto::MessageAcceptanceResult {
    let request = tau_proto::MessageAcceptanceRequest {
        request_id: "pin".into(),
        session_id: h.session_runtime.current_session_id.clone(),
        mode: if matches!(reconciliation, Some(ReconciliationPin::Retained { .. })) {
            tau_proto::MessageAcceptanceMode::ExistingOnly
        } else {
            tau_proto::MessageAcceptanceMode::AcceptNew
        },
        report,
    };
    h.handle_extension_message(
        &crate::test_connection_id("bridge"),
        HarnessInputMessage::PinnedMessageAcceptance(Box::new(PinnedMessageAcceptance {
            reconciliation,
            request,
            connection: connection.clone(),
            endpoint: endpoint.clone(),
        })),
    )
    .expect("publish pinned");
    sink.lock()
        .expect("sink")
        .drain(..)
        .find_map(|f| match f.frame {
            HarnessOutputMessage::MessageAcceptanceResult(result) => Some(result),
            _ => None,
        })
        .expect("acceptance response")
}

pub(super) fn assert_worker_receipt(
    h: &Harness,
    worker: &AgentId,
    main: &AgentId,
    generation: tau_proto::ObservationId,
    source: &str,
) {
    let tree = h
        .session_runtime
        .agent_store
        .agent(worker.as_str())
        .expect("loaded worker");
    assert!(tree.has_route_notice(generation));
    let history = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(worker.as_str())
        .expect("worker records");
    let receipts = history
        .iter()
        .filter_map(|r| match &r.event {
            Event::AgentMessageReceived(m)
                if m.kind == tau_proto::AgentMessageKind::RouteAssignment(generation) =>
            {
                Some(m)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 1);
    let m = receipts[0];
    assert_eq!((&m.sender_id, &m.recipient_id), (main, worker));
    assert_eq!(m.delivery_delay, None);
    assert!(m.message.body().contains(source));
    assert!(m.message.body().contains("Triage incoming reports"));
}

/// Retrying a dropped notice preserves the committed assignment generation.
#[test]
fn retry_worker_notice_after_assignment_and_restart() {
    let dir = TempDir::new().expect("state directory");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    configure_main_role(&mut h, "engineer");
    let main = h
        .ensure_main_agent()
        .expect("main creation")
        .expect("available main");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let channel = resource(&main, &["infra"], RouteLifetime::Stable);
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Advertise {
                resource: channel.clone()
            }
        ),
        ChannelRouteOutcome::Updated
    );
    let observer = connect_ready_configured_extension(
        &mut h,
        "route-observer",
        "route-observer",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "route-observer",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("interceptor operation");
    let call = control(
        &mut h,
        &main,
        serde_json::json!({"operation":"assign","source":channel.locator,"target":worker,"purpose":"Triage incoming reports"}),
    );
    assert!(matches!(
        intercepted_payload(&observer).0,
        Event::AgentMessageReceived(_)
    ));
    h.handle_extension_event(
        "route-observer",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("interceptor operation");
    let ChannelRouteOutcome::Assigned { generation, .. } = rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::SelectFresh {
            resource: channel.clone(),
        },
    ) else {
        panic!("assignment survived receipt drop")
    };
    assert!(
        !h.session_runtime
            .agent_store
            .agent(worker.as_str())
            .expect("loaded worker")
            .has_route_notice(generation)
    );
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&call)
    );
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume session");
    assert!(
        !h.session_runtime
            .agent_store
            .agent(worker.as_str())
            .expect("loaded worker after resume")
            .has_route_notice(generation)
    );
    let history = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(worker.as_str())
        .expect("worker records after resume");
    assert!(!history.iter().any(|record| matches!(
        &record.event,
        Event::AgentMessageReceived(message)
            if message.kind == tau_proto::AgentMessageKind::RouteAssignment(generation)
    )));
    for _ in 0..2 {
        control(
            &mut h,
            &main,
            serde_json::json!({"operation":"notify","generation":generation}),
        );
        assert_worker_receipt(&h, &worker, &main, generation, channel.locator.as_str());
    }
    h.shutdown().expect("shutdown");
}

#[test]
fn channel_route_assign_select_restart_and_clear_do_not_replay_effects() {
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let channel = resource(&main, &["infra"], RouteLifetime::Stable);
    let topic = resource(&main, &["infra", "builds"], RouteLifetime::Stable);
    let live = resource(
        &main,
        &["conn-1"],
        RouteLifetime::Live {
            incarnation: "nonce".into(),
        },
    );
    let assign = |h: &mut Harness, r: &RouteResource, actor: &AgentId| {
        control(
            h,
            actor,
            serde_json::json!({"operation":"assign","purpose":"Triage incoming reports","source":r.locator,"target":worker}),
        )
    };
    let select = |h: &mut Harness, sink: &_, r: &RouteResource| {
        rpc(
            h,
            sink,
            ChannelRouteOperation::SelectFresh {
                resource: r.clone(),
            },
        )
    };
    for r in [&channel, &live] {
        assert_eq!(
            rpc(
                &mut h,
                &sink,
                ChannelRouteOperation::Advertise {
                    resource: r.clone()
                }
            ),
            ChannelRouteOutcome::Updated
        );
        assign(&mut h, r, &worker);
        assert!(matches!(
            select(&mut h, &sink, r),
            ChannelRouteOutcome::Ordinary { .. }
        ));
        for purpose in [None, Some("   ")] {
            let mut args =
                serde_json::json!({"operation":"assign", "target":worker,"source":r.locator});
            if let Some(text) = purpose {
                args["purpose"] = text.into();
            }
            control(&mut h, &main, args);
            assert!(matches!(
                select(&mut h, &sink, r),
                ChannelRouteOutcome::Ordinary { .. }
            ));
        }
        assign(&mut h, r, &main);
        let out = select(&mut h, &sink, r);
        assert!(
            matches!(&out,ChannelRouteOutcome::Assigned{issuer,target,..} if issuer.member.agent == main && target.member.agent == worker),
            "{out:?}"
        );
        let ChannelRouteOutcome::Assigned { generation, .. } = out else {
            unreachable!()
        };
        control(
            &mut h,
            &main,
            serde_json::json!({"operation":"notify", "generation":generation}),
        );
        assert_worker_receipt(&h, &worker, &main, generation, r.locator.as_str());
    }
    let ChannelRouteOutcome::Assigned {
        generation,
        target: before,
        connection,
        ..
    } = select(&mut h, &sink, &topic)
    else {
        panic!("topic must inherit channel")
    };
    let sibling = resource(&main, &["infrastructure"], RouteLifetime::Stable);
    assert!(matches!(
        select(&mut h, &sink, &sibling),
        ChannelRouteOutcome::Ordinary { .. }
    ));
    // A stable clear held in interception must not commit during shutdown
    // drain.
    let observer = connect_ready_configured_extension(
        &mut h,
        "route-observer",
        "route-observer",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "route-observer",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::SESSION_CHANNEL_ROUTE_CHANGED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept route changes");
    let parked = control(
        &mut h,
        &main,
        serde_json::json!({"operation":"clear","generation":generation}),
    );
    assert!(matches!(
        intercepted_payload(&observer).0,
        Event::SessionChannelRouteChanged(_)
    ));
    assert!(
        h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&parked)
    );
    h.shutdown().expect("shutdown");
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&parked)
    );
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let sink = connect(&mut h);
    assert!(matches!(
        accept(&mut h, &sink, &topic, &connection, &before),
        tau_proto::MessageAcceptanceOutcome::Unknown { .. }
    ));
    let recovered = select(&mut h, &sink, &topic);
    assert!(
        matches!(recovered, ChannelRouteOutcome::Assigned{generation:g,..} if g == generation),
        "{recovered:?}"
    );
    assert!(matches!(
        select(&mut h, &sink, &live),
        ChannelRouteOutcome::Ordinary { .. }
    ));
    let ChannelRouteOutcome::Assigned {
        target: pinned,
        connection,
        ..
    } = recovered
    else {
        unreachable!()
    };
    h.agent_runtime.agent_registry.roster_loaded.remove(&worker);
    assert_eq!(select(&mut h, &sink, &topic), ChannelRouteOutcome::Inactive);
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"clear","generation":generation}),
    );
    assert!(matches!(
        select(&mut h, &sink, &topic),
        ChannelRouteOutcome::Ordinary { .. }
    ));
    // Reclamation governs *new* selections. An already selected, still-loaded
    // incarnation owns its incoming message even if the rule has since cleared.
    h.agent_runtime
        .agent_registry
        .roster_loaded
        .insert(worker.clone());
    for expected in [false, true] {
        assert_eq!(
            accept(&mut h, &sink, &topic, &connection, &pinned),
            tau_proto::MessageAcceptanceOutcome::Accepted {
                duplicate: expected
            }
        );
    }
    let deliveries = |h: &mut Harness, id: &AgentId| {
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("journal")
            .into_iter()
            .filter_map(|r| match r.event {
                Event::MessageDelivered(f) => Some(f),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(deliveries(&mut h, &main).is_empty());
    let actual = deliveries(&mut h, &worker);
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0].source_locator.as_ref(), Some(&topic.locator));
    assert_eq!(actual[0].sender.stable_id, "sender-9");
    assert_eq!(actual[0].text, "payload for the worker only");
    let event = Event::MessageDelivered(actual.into_iter().next().expect("one"));
    let rendered = serde_json::to_string(
        &tau_proto::project_message_fact(&event)
            .expect("message fact")
            .expect("projection")
            .item,
    )
    .expect("rendered");
    assert!(rendered.contains("bridge/infra/builds"));
    h.shutdown().expect("shutdown");
}

/// A presentation alias cannot turn a tracked non-route invocation into route
/// control.
#[test]
fn channel_route_dispatch_uses_tracked_internal_name() {
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    let caller = ensure_test_user_agent(&mut h);
    let call = AgentToolCall {
        call_ref: None,
        id: "status-alias".into(),
        tool_type: tau_proto::ToolType::Function,
        name: ToolName::new("status"),
        arguments: tau_proto::json_to_cbor(&serde_json::json!({"operation":"list"})),
    };
    h.ensure_harness_owned_tool_tracking(&caller, &call, &ToolName::new("route"));
    let presented = tau_proto::ToolStarted {
        model_visible_name: None,
        call_id: call.id,
        tool_name: ToolName::new("route"),
        arguments: call.arguments,
        agent_id: caller,
        originator: tau_proto::PromptOriginator::User,
        parent_call_id: None,
        invocation_policy: Default::default(),
    };
    assert!(!crate::InternalToolHost::new(&mut h).try_handle_channel_route(&presented));
    h.shutdown().expect("shutdown");
}

#[test]
fn route_rejection_omits_malformed_source_from_display() {
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    for source in ["!bridge/\x1b[0m", "&other-peer/@not\nan-agent"] {
        let call = control(
            &mut h,
            &main,
            serde_json::json!({"operation":"deny","source":source}),
        );
        let display = terminal_display(&h, &call);
        assert_eq!(display.mode, "deny");
        assert!(display.args.is_empty());
        assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
    }
    h.shutdown().expect("shutdown");
}

/// Reassignment publishes independently intercepted receipts. Losing one and
/// retrying after restart must not repeat the policy effect or the other note.
#[test]
fn changed_reassigned_and_removed_routes_wake_each_affected_worker_once() {
    use serde_json::json;
    use tau_proto::AgentMessageKind;

    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let alice =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let bob = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let channel = resource(&main, &["infra"], RouteLifetime::Stable);
    rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::Advertise {
            resource: channel.clone(),
        },
    );
    let assign = |h: &mut Harness, worker: &AgentId, purpose: &str| {
        control(
            h,
            &main,
            json!({"operation":"assign","source":channel.locator,"target":worker,"purpose":purpose}),
        )
    };
    let notes = |h: &Harness, worker: &AgentId| {
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(worker.as_str())
            .expect("worker events")
            .iter()
            .filter_map(|record| match &record.event {
                Event::AgentMessageReceived(m)
                    if matches!(m.kind, AgentMessageKind::RouteAssignment(_)) =>
                {
                    assert_eq!(m.delivery_delay, None);
                    assert_eq!(m.sender_id, main);
                    assert!(m.message.body().contains(channel.locator.as_str()));
                    Some(m.message.body().to_owned())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assign(&mut h, &alice, "investigate");
    assign(&mut h, &alice, "monitor");
    let before = notes(&h, &alice);
    assert_eq!(before.len(), 2);
    assert!(before[0].contains("assigned") && before[0].contains("investigate"));
    assert!(before[1].contains("changed") && before[1].contains("monitor"));
    let observer = connect_ready_configured_extension(
        &mut h,
        "route-observer",
        "route-observer",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "route-observer",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    let call = assign(&mut h, &bob, "resolve");
    let Event::AgentMessageReceived(removal) = intercepted_payload(&observer).0 else {
        panic!("missing removal")
    };
    assert_eq!(removal.recipient_id, alice);
    let AgentMessageKind::RouteAssignment(id) = removal.kind else {
        panic!("missing receipt ID")
    };
    for action in [InterceptAction::Drop, InterceptAction::Pass(None)] {
        assert!(
            h.tool_routing
                .tool_runtime
                .pending_tools
                .contains_key(&call)
        );
        h.handle_extension_event(
            "route-observer",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
        )
        .expect("reply");
    }
    assert!(
        !h.tool_routing
            .tool_runtime
            .pending_tools
            .contains_key(&call)
    );
    assert!(event_log_events(&h).iter().any(|e| matches!(e,Event::ToolError(err) if err.call_id==call && err.message.contains(&id.to_string()) && err.message.contains(&format!("@{bob}: delivered")) && err.message.contains(&format!("@{alice}: notice pending")))));
    let display = terminal_display(&h, &call);
    assert_eq!(display.mode, "assign");
    assert_eq!(display.args, channel.locator.message_address());
    assert_eq!(display.info_chips, [format!("@{bob}")]);
    assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
    assert_eq!(display.status_text, "committed, notice pending");
    assert_eq!(notes(&h, &alice), before);
    let grant = notes(&h, &bob);
    assert_eq!(grant.len(), 1);
    assert!(grant[0].contains("assigned") && grant[0].contains("resolve"));
    let ChannelRouteOutcome::Assigned { generation, .. } = rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::SelectFresh {
            resource: channel.clone(),
        },
    ) else {
        panic!("reassignment missing")
    };
    assert!(grant[0].contains(&generation.to_string()));
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert_eq!(notes(&h, &alice), before);
    for _ in 0..2 {
        let notify = control(&mut h, &main, json!({"operation":"notify","generation":id}));
        let display = terminal_display(&h, &notify);
        assert_eq!(display.mode, "notify");
        assert_eq!(display.status_text, "ok");
    }
    let after = notes(&h, &alice);
    assert_eq!(after.len(), 3);
    assert!(after[2].contains("removed") && after[2].contains("monitor"));
    assert_eq!(notes(&h, &bob), grant);
    for _ in 0..2 {
        control(
            &mut h,
            &main,
            json!({"operation":"clear","generation":generation}),
        );
    }
    let after = notes(&h, &bob);
    assert_eq!(after.len(), 2);
    assert!(
        after[1].contains("removed")
            && after[1].contains("resolve")
            && after[1].contains(&generation.to_string())
    );
    h.shutdown().expect("shutdown");
}

/// A dropped handoff neither rolls policy back nor makes the bridge redeliver.
#[test]
fn forward_current_native_retries_only_the_copy_after_restart() {
    use tau_proto::AgentMessageKind;
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let channel = resource(&main, &["infra"], RouteLifetime::Stable);
    let topic = resource(&main, &["infra", "builds"], RouteLifetime::Stable);
    let sibling = resource(&main, &["infrastructure"], RouteLifetime::Stable);
    for r in [&topic, &sibling] {
        assert_eq!(
            rpc(
                &mut h,
                &sink,
                ChannelRouteOperation::Advertise {
                    resource: r.clone()
                }
            ),
            ChannelRouteOutcome::Updated
        );
    }
    let select = |h: &mut Harness| {
        rpc(
            h,
            &sink,
            ChannelRouteOperation::SelectFresh {
                resource: topic.clone(),
            },
        )
    };
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Advertise {
                resource: channel.clone()
            }
        ),
        ChannelRouteOutcome::Updated
    );
    let ChannelRouteOutcome::Ordinary {
        connection,
        endpoint,
    } = select(&mut h)
    else {
        panic!("main")
    };
    assert!(matches!(
        accept(&mut h, &sink, &topic, &connection, &endpoint),
        tau_proto::MessageAcceptanceOutcome::Accepted { .. }
    ));
    let current = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(main.as_str())
        .expect("main history")
        .into_iter()
        .find(|r| matches!(r.event, Event::MessageDelivered(_)))
        .expect("input")
        .seq
        .get()
        .to_string();
    let tree = h
        .session_runtime
        .agent_store
        .agent(main.as_str())
        .expect("main");
    let prompt = crate::prompt::assemble_prompt_context_from(tree, tree.head())
        .context
        .flatten();
    assert!(prompt.iter().any(|item| matches!(item,tau_proto::ContextItem::Message(m) if m.content.iter().any(|part| matches!(part, tau_proto::ContentPart::Text{text} if text.contains(&format!("route.current=\"{current}\"")))))));
    let assign = |h: &mut Harness, id: &str| {
        control(
            h,
            &main,
            serde_json::json!({"operation":"forward","source":channel.locator.message_address(),"current":id,"target":worker,"purpose":"Triage incoming reports"}),
        )
    };
    let wrong = control(
        &mut h,
        &main,
        serde_json::json!({"operation":"forward","source":sibling.locator,"target":worker,"purpose":"unrelated","current":current}),
    );
    assert!(event_log_events(&h).iter().any(|e| matches!(e,Event::ToolError(err) if err.call_id==wrong && err.message.contains("does not cover"))));
    assert_eq!(
        terminal_display(&h, &wrong).status_text,
        "assigned resource does not cover current sender"
    );
    assign(&mut h, "0");
    assert!(matches!(
        select(&mut h),
        ChannelRouteOutcome::Ordinary { .. }
    ));
    let observer = connect_ready_configured_extension(
        &mut h,
        "route-observer",
        "route-observer",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "route-observer",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_MESSAGE_RECEIVED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    let call = assign(&mut h, &current);
    assert!(
        matches!(intercepted_payload(&observer).0,Event::AgentMessageReceived(m) if matches!(m.kind,AgentMessageKind::RouteAssignment(_)))
    );
    for action in [InterceptAction::Pass(None), InterceptAction::Drop] {
        h.handle_extension_event(
            "route-observer",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply { action })),
        )
        .expect("reply");
    }
    let ChannelRouteOutcome::Assigned {
        generation, target, ..
    } = select(&mut h)
    else {
        panic!("assigned")
    };
    assert_eq!(target.member.agent, worker);
    assign(&mut h, &current);
    assert!(
        matches!(select(&mut h),ChannelRouteOutcome::Assigned{generation:id,..} if id==generation)
    );
    assert!(event_log_events(&h).iter().any(|e| matches!(e,Event::ToolError(err) if err.call_id==call && err.message.contains("assigned, not forwarded") && err.message.contains(&generation.to_string()))));
    let failed = terminal_display(&h, &call);
    assert_eq!(failed.mode, "forward");
    assert_eq!(
        failed.info_chips,
        [format!("@{worker}"), format!("current #{current}")]
    );
    assert_eq!(failed.status, tau_proto::ToolUseStatus::Error);
    assert_eq!(failed.status_text, "assigned, not forwarded");
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let copies = |h: &Harness| {
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(worker.as_str())
            .expect("history")
            .into_iter()
            .filter_map(|r| match r.event {
                Event::AgentMessageReceived(m) if m.kind == AgentMessageKind::Message => Some(m),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let retry = |h: &mut Harness, id: &str| {
        control(
            h,
            &main,
            serde_json::json!({"operation":"forward","current":id,"generation":generation}),
        )
    };
    retry(&mut h, "0");
    assert!(copies(&h).is_empty());
    for _ in 0..2 {
        let call = retry(&mut h, &current);
        let display = terminal_display(&h, &call);
        assert_eq!(display.mode, "forward retry");
        assert_eq!(display.args, channel.locator.message_address());
        assert_eq!(
            display.info_chips,
            [format!("@{worker}"), format!("copied #{current}")]
        );
        assert_eq!(display.status_text, "ok");
    }
    let copy = copies(&h);
    assert_eq!(copy.len(), 1);
    assert_eq!(copy[0].delivery_delay, None);
    assert_eq!(copy[0].message.body(), "payload for the worker only");
    let rendered = copy[0].message.render();
    assert!(
        rendered.contains("sender_ref=\"sender-9\"")
            && rendered.contains("source=\"!bridge/infra/builds\""),
        "{rendered}"
    );
    assert_worker_receipt(&h, &worker, &main, generation, channel.locator.as_str());
    h.shutdown().expect("shutdown");
}

/// Native admission is based on raw bytes. A local rich copy may be too
/// large even when no other input is pending. Leave policy unchanged then.
#[test]
fn forward_current_rejects_intrinsically_oversized_copy_before_assignment() {
    let dir = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let channel = resource(&main, &["infra"], RouteLifetime::Stable);
    rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::Advertise {
            resource: channel.clone(),
        },
    );
    let select = |h: &mut Harness| {
        rpc(
            h,
            &sink,
            ChannelRouteOperation::SelectFresh {
                resource: channel.clone(),
            },
        )
    };
    let ChannelRouteOutcome::Ordinary {
        connection,
        endpoint,
    } = select(&mut h)
    else {
        panic!("ordinary")
    };
    let mut message = tau_proto::MessageDelivered::new(
        tau_proto::RawMessagePublisherId::new("ignored"),
        tau_proto::MessageAgentTarget::new(main.as_str()),
        tau_proto::MessageFactId::new("large"),
        tau_proto::MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "\\".repeat(128 * 1024),
    );
    message.source_locator = Some(channel.locator.clone());
    message.delivery_delay = Some(Duration::MAX);
    assert!(matches!(
        submit_report(&mut h, &sink, &connection, &endpoint, None, message).outcome,
        tau_proto::MessageAcceptanceOutcome::Accepted { .. }
    ));
    let current = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(main.as_str())
        .expect("history")
        .into_iter()
        .find(|r| matches!(r.event, Event::MessageDelivered(_)))
        .expect("input")
        .seq
        .get()
        .to_string();
    let call = control(
        &mut h,
        &main,
        serde_json::json!({"operation":"forward","current":current,"target":worker,"purpose":"Take over"}),
    );
    assert!(event_log_events(&h).iter().any(|e|matches!(e,Event::ToolError(err) if err.call_id==call && err.message.contains("too large for local forwarding"))));
    assert!(matches!(
        select(&mut h),
        ChannelRouteOutcome::Ordinary { .. }
    ));
    h.shutdown().expect("shutdown");
}

/// A bridge can reuse a human-readable locator under another installation.
/// Neither a late pinned report nor a retained fact may follow it there.
#[test]
fn forward_current_fences_native_installation_from_selection_onward() {
    for late in [false, true] {
        let dir = TempDir::new().expect("dir");
        let mut h = quiet_provider_harness(dir.path()).expect("launch");
        configure_main_role(&mut h, "engineer");
        let main = h.ensure_main_agent().expect("main").expect("available");
        let worker =
            h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
        let sink = connect(&mut h);
        let original = resource(&main, &["infra"], RouteLifetime::Stable);
        let replacement = RouteResource {
            scope: NativeScope::new(
                vec!["different".into()],
                vec!["infra".into()],
                RouteLifetime::Stable,
            )
            .expect("scope"),
            ..original.clone()
        };
        let advertise = |h: &mut Harness, resource: &RouteResource| {
            assert_eq!(
                rpc(
                    h,
                    &sink,
                    ChannelRouteOperation::Advertise {
                        resource: resource.clone()
                    }
                ),
                ChannelRouteOutcome::Updated
            )
        };
        advertise(&mut h, &original);
        let ChannelRouteOutcome::Ordinary {
            connection,
            endpoint,
        } = rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::SelectFresh {
                resource: original.clone(),
            },
        )
        else {
            panic!("ordinary")
        };
        if late {
            advertise(&mut h, &replacement);
        }
        assert!(matches!(
            accept(&mut h, &sink, &original, &connection, &endpoint),
            tau_proto::MessageAcceptanceOutcome::Accepted { .. }
        ));
        if !late {
            advertise(&mut h, &replacement);
        }
        let current = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(main.as_str())
            .expect("history")
            .into_iter()
            .find(|r| matches!(r.event, Event::MessageDelivered(_)))
            .expect("input")
            .seq
            .get()
            .to_string();
        let call = control(
            &mut h,
            &main,
            serde_json::json!({"operation":"forward","current":current,"target":worker,"purpose":"Handle infra"}),
        );
        assert!(event_log_events(&h).iter().any(|e|matches!(e,Event::ToolError(err) if err.call_id==call && err.message.contains("replaced"))));
        assert!(matches!(
            rpc(
                &mut h,
                &sink,
                ChannelRouteOperation::SelectFresh {
                    resource: replacement
                }
            ),
            ChannelRouteOutcome::Ordinary { .. }
        ));
        assert!(
            !h.session_runtime
                .agent_store
                .snapshot_agent_events_for_test(worker.as_str())
                .expect("history")
                .iter()
                .any(|r| matches!(r.event, Event::AgentMessageReceived(_)))
        );
        h.shutdown().expect("shutdown");
    }
}
