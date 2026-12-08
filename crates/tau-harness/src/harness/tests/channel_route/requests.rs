//! Drive the bridge's private protocol and the agent tool path independently.
use serde_json::json;
use tau_proto::channel_route::RouteRequestReceipt;

use super::super::dispatch::shared_test_tool_spec;
use super::*;

fn park(h: &mut Harness, event: tau_proto::EventName) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let sink = connect_ready_configured_extension(
        h,
        "request-observer",
        "request-observer",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "request-observer",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(event)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("interceptor");
    sink
}
fn release(h: &mut Harness) {
    h.handle_extension_event(
        "request-observer",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
    h.handle_disconnect(&crate::test_connection_id("request-observer"));
}

#[test]
fn requester_owns_fresh_native_send_after_main_decision() {
    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    let backing = ToolName::new("bridge_send");
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .enable_tools = vec![backing.clone()];
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    h.tool_routing.registry.register(
        &crate::test_connection_id("bridge"),
        shared_test_tool_spec(backing.as_str()),
    );
    let resource = resource(&main, &["#incident", "thread"], RouteLifetime::Stable);
    let locator = resource.locator.to_string();
    rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::Advertise {
            resource: resource.clone(),
        },
    );
    let key = tau_proto::ObservationId::random();
    let offer = OutboundDestination {
        resource,
        key,
        reply: None,
        requestable: true,
        actions: vec![RouteAction {
            name: "message".into(),
            backing,
            options: json!({"type":"object","additionalProperties":false}),
            modes: vec![],
            attachments_only: false,
        }],
    };
    let ChannelRouteOutcome::Offered { handle, .. } = outbound::out(
        &mut h,
        &sink,
        OutboundRequest::Offer {
            destination: Box::new(offer.clone()),
        },
    ) else {
        panic!("native offer")
    };
    let send = |h: &mut Harness, body: &str| {
        outbound::invoke(
            h,
            &sink,
            &worker,
            "message",
            json!({"recipient_id":locator,"message":body}),
        )
    };
    let requests = |h: &Harness| {
        h.session_runtime
            .agent_store
            .agent(main.as_str())
            .expect("main")
            .route_requests()
            .map(|r| r.id)
            .collect::<Vec<_>>()
    };
    let latest_error = |h: &Harness| {
        event_log_events(h)
            .into_iter()
            .rev()
            .find_map(|e| match e {
                Event::ToolError(err) => Some(err.message),
                _ => None,
            })
            .expect("error")
    };
    assert!(
        outbound::invoke(
            &mut h,
            &sink,
            &worker,
            "message",
            json!({"recipient_id":locator,"message":"bad parameters", "options":{"bad":true}})
        )
        .is_none()
    );
    assert!(requests(&h).is_empty());
    let interceptor = park(&mut h, tau_proto::EventName::AGENT_MESSAGE_RECEIVED);
    assert!(send(&mut h, "intercepted original").is_none());
    assert!(matches!(
        intercepted_payload(&interceptor).0,
        Event::AgentMessageReceived(_)
    ));
    assert!(requests(&h).is_empty());
    let role = h.config.available_roles.remove("engineer").expect("role");
    release(&mut h);
    assert!(requests(&h).is_empty());
    assert!(!latest_error(&h).contains("was notified"));
    h.config.available_roles.insert("engineer".into(), role);
    assert!(send(&mut h, "only my main should see the first body").is_none());
    assert!(latest_error(&h).contains(&format!("@{main} was notified to approve or reject")));
    let [first] = requests(&h).try_into().expect("one request");
    assert!(event_log_events(&h).iter().any(|e|matches!(e,Event::AgentMessageReceived(m) if m.sender_id==worker && m.recipient_id==main && m.message.body().contains("only my main should see the first body"))));
    assert!(send(&mut h, "another try").is_none());
    assert_eq!(requests(&h), [first]);
    control(
        &mut h,
        &worker,
        json!({"operation":"reject","request":first}),
    );
    assert!(
        !h.session_runtime
            .agent_store
            .agent(worker.as_str())
            .expect("worker")
            .route_request_decided(first)
    );
    let interceptor = park(&mut h, tau_proto::EventName::AGENT_MESSAGE_RECEIVED);
    control(&mut h, &main, json!({"operation":"reject","request":first}));
    assert!(matches!(
        intercepted_payload(&interceptor).0,
        Event::AgentMessageReceived(_)
    ));
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .required_tools
        .push(ToolName::new("missing_route_dependency"));
    assert!(h.peer_member(&main).is_some());
    assert!(!h.main_agent_is_eligible(&main));
    release(&mut h);
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .required_tools
        .pop();
    assert!(
        !h.session_runtime
            .agent_store
            .agent(worker.as_str())
            .expect("worker")
            .route_request_decided(first)
    );
    control(&mut h, &main, json!({"operation":"reject","request":first}));
    assert!(
        h.session_runtime
            .agent_store
            .agent(worker.as_str())
            .expect("worker")
            .route_request_decided(first)
    );
    assert!(send(&mut h, "second request").is_none());
    let second = *requests(&h)
        .iter()
        .find(|id| **id != first)
        .expect("new request");
    control(
        &mut h,
        &main,
        json!({"operation":"assign","request":first,"purpose":"stale"}),
    );
    assert!(latest_error(&h).contains("already decided"));
    let expired = second;
    let observer = park(&mut h, tau_proto::EventName::SESSION_CHANNEL_ROUTE_CHANGED);
    control(
        &mut h,
        &main,
        json!({"operation":"assign","request":expired,"purpose":"retired during interception"}),
    );
    assert!(matches!(
        intercepted_payload(&observer).0,
        Event::SessionChannelRouteChanged(_)
    ));
    assert_eq!(
        outbound::out(
            &mut h,
            &sink,
            OutboundRequest::Retire {
                destination: handle
            }
        ),
        ChannelRouteOutcome::Updated
    );
    release(&mut h);
    assert!(
        !h.session_runtime
            .agent_store
            .agent(worker.as_str())
            .expect("worker")
            .route_request_decided(expired)
    );
    assert!(matches!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::SelectFresh {
                resource: offer.resource.clone()
            }
        ),
        ChannelRouteOutcome::Ordinary { .. }
    ));
    control(
        &mut h,
        &main,
        json!({"operation":"assign","request":expired,"purpose":"stale offer"}),
    );
    assert!(latest_error(&h).contains("no longer assignable"));
    // Rejecting a retired request closes just that receipt without assigning
    // the replacement.
    control(
        &mut h,
        &main,
        json!({"operation":"reject","request":expired}),
    );
    let key = tau_proto::ObservationId::random();
    let fresh = OutboundDestination { key, ..offer };
    assert!(matches!(
        outbound::out(
            &mut h,
            &sink,
            OutboundRequest::Offer {
                destination: Box::new(fresh)
            }
        ),
        ChannelRouteOutcome::Offered { .. }
    ));
    assert!(send(&mut h, "third request").is_none());
    let second = *requests(&h)
        .iter()
        .find(|id| **id != first && **id != expired)
        .expect("fresh offer request");
    control(
        &mut h,
        &main,
        json!({"operation":"assign","source":locator,"target":worker,"purpose":"investigate the incident"}),
    );
    assert!(event_log_events(&h).iter().any(|e|matches!(e,Event::AgentMessageReceived(m) if m.recipient_id==worker && m.delivery_delay==Some(std::time::Duration::MAX) && matches!(m.route_request.as_deref(),Some(RouteRequestReceipt::Decided{request,granted:Some(_),..}) if *request==second) && m.message.body().contains("investigate the incident"))));
    assert!(
        !sink
            .lock()
            .expect("sink")
            .iter()
            .any(|f| matches!(f.frame, HarnessOutputMessage::OutboundInvoke(_)))
    );
    let invoke = send(&mut h, "deliberate fresh send").expect("authorized native invocation");
    assert_eq!(invoke.destination, key);
    assert_eq!(
        invoke.arguments.message.as_deref(),
        Some("deliberate fresh send")
    );
    assert_eq!(
        outbound::out(
            &mut h,
            &sink,
            OutboundRequest::Admit {
                attempt: invoke.attempt
            }
        ),
        ChannelRouteOutcome::Updated
    );
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert_eq!(requests(&h).len(), 3);
    let tree = h
        .session_runtime
        .agent_store
        .agent(worker.as_str())
        .expect("restored worker");
    assert!(tree.route_request_decided(first) && tree.route_request_decided(second));
    assert!(tree.route_request_decided(expired));
    h.shutdown().expect("shutdown");
}
