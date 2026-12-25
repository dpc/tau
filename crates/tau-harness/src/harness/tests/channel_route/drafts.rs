//! Drive the bridge's private protocol and the agent tool path independently.
use serde_json::json;

use super::super::dispatch::shared_test_tool_spec;
use super::*;

fn park(h: &mut Harness, event: tau_proto::EventName) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let sink = connect_ready_configured_extension(
        h,
        "draft-observer",
        "draft-observer",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "draft-observer",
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
        "draft-observer",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release");
    h.handle_disconnect(&crate::test_connection_id("draft-observer"));
}

#[cfg(feature = "codemode-integration-tests")]
#[test]
fn unauthorized_peer_sends_wake_only_local_main_after_draft_commit() {
    for (address, target) in [
        ("&offline-peer", None),
        ("&offline-peer/@remote-worker", Some("remote-worker")),
    ] {
        for commit in [true, false] {
            check_peer_draft(address, target, commit);
        }
    }
}

#[cfg(feature = "codemode-integration-tests")]
fn check_peer_draft(recipient: &str, target: Option<&str>, commit: bool) {
    use tau_proto::ExternalAgentMessageRecipient;

    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .enable_tools
        .push(ToolName::new("message"));
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    make_notification_delivery_immediate(&mut h);
    let body = "café ☕";
    let observer = park(&mut h, tau_proto::EventName::AGENT_MESSAGE_RECEIVED);
    let call = AgentToolCall {
        call_ref: None,
        id: "peer-draft".into(),
        tool_type: tau_proto::ToolType::Function,
        name: ToolName::new("message"),
        arguments: tau_proto::json_to_cbor(&json!({"recipient_id":recipient,"message":body})),
    };
    h.ensure_harness_owned_tool_tracking(&worker, &call, &call.name);
    crate::InternalToolHost::new(&mut h)
        .publish_external_agent_message(
            &worker,
            "offline-peer".parse().expect("session"),
            target.map_or(ExternalAgentMessageRecipient::BareEntrypoint, |id| {
                ExternalAgentMessageRecipient::Exact(id.parse().expect("agent"))
            }),
            body.to_owned(),
            call.id.clone(),
            call.name,
            call.tool_type,
            call.arguments,
            None,
        )
        .expect("start local draft");
    assert!(matches!(
        intercepted_payload(&observer).0,
        Event::AgentMessageReceived(draft)
            if draft.sender_id == worker
                && draft.recipient_id == main
                && draft.sender_session_id.is_none()
                && draft.route_request.is_none()
                && draft.message.body().contains(&format!("source {recipient},"))
                && draft.message.body().ends_with(body)
    ));
    assert!(h.peer_messaging.selecting.is_empty(), "no remote selection");
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentPromptCreated(_)))
    );
    let role = (!commit).then(|| h.config.available_roles.remove("engineer").expect("role"));
    release(&mut h);
    if let Some(role) = role {
        h.config.available_roles.insert("engineer".into(), role);
    }
    let events = event_log_events(&h);
    let prompts = events
        .iter()
        .filter_map(|event| match event {
            Event::AgentPromptCreated(prompt) => Some(prompt),
            _ => None,
        })
        .collect::<Vec<_>>();
    if commit {
        let [prompt] = prompts.as_slice() else {
            panic!("expected one local prompt for {recipient}");
        };
        assert_eq!(prompt.agent_id, main);
        assert!(
            serde_json::to_string(&prompt.context)
                .expect("context")
                .contains(body)
        );
    } else {
        assert!(prompts.is_empty(), "failed draft cannot wake main");
    }
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::AgentMessageSent(_)))
    );
    let errors = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolError(error) if error.call_id == call.id => Some(error),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [error] = errors.as_slice() else {
        panic!("expected one terminal error for {recipient}, commit={commit}: {errors:?}");
    };
    let reason = if commit {
        "received your attempt"
    } else {
        "Local draft delivery failed"
    };
    assert!(error.message.contains(reason), "{}", error.message);
    let display = error.display.as_ref().expect("local draft error row");
    assert_eq!(display.args, recipient);
    assert_eq!(display.stats.bytes, Some(body.len() as u64));
    assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
    assert!(display.status_text.is_empty());
    assert!(display.payload.is_none());
    h.shutdown().expect("shutdown");
}

#[test]
fn native_drafts_stay_local_until_worker_sends_again() {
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
        outbound::invoke_tracked(
            h,
            &sink,
            &worker,
            "message",
            json!({"recipient_id":locator,"message":body}),
        )
    };
    let drafts = |h: &Harness| {
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(main.as_str())
            .expect("main")
            .into_iter()
            .filter_map(|e| match e.event {
                Event::AgentMessageReceived(m)
                    if m.sender_id == worker && m.recipient_id == main =>
                {
                    assert!(m.route_request.is_none());
                    Some(m.message.body().to_owned())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let assert_error = |h: &Harness, id: ToolCallId, expected: &str, body: &str| {
        let errors = event_log_events(h)
            .into_iter()
            .filter_map(|e| match e {
                Event::ToolError(err) if err.call_id == id => Some(err),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(errors.as_slice(), [error] if error.message.contains(expected)),
            "{id}: {errors:?}"
        );
        let display = errors[0].display.as_ref().expect("native draft display");
        assert_eq!(display.args, locator);
        assert_eq!(display.stats.bytes, Some(body.len() as u64));
        assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
        assert!(display.status_text.is_empty());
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
    assert!(drafts(&h).is_empty());
    let interceptor = park(&mut h, tau_proto::EventName::AGENT_MESSAGE_RECEIVED);
    let (id, dispatch) = send(&mut h, "intercepted original");
    assert!(dispatch.is_none());
    assert!(matches!(
        intercepted_payload(&interceptor).0,
        Event::AgentMessageReceived(_)
    ));
    assert!(drafts(&h).is_empty());
    let role = h.config.available_roles.remove("engineer").expect("role");
    release(&mut h);
    assert!(drafts(&h).is_empty());
    assert_error(
        &h,
        id,
        "Local draft delivery failed",
        "intercepted original",
    );
    h.config.available_roles.insert("engineer".into(), role);
    let observer = park(&mut h, tau_proto::EventName::AGENT_MESSAGE_RECEIVED);
    let (id, dispatch) = send(&mut h, "retired while intercepted");
    assert!(dispatch.is_none());
    assert!(matches!(
        intercepted_payload(&observer).0,
        Event::AgentMessageReceived(_)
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
    assert!(drafts(&h).is_empty());
    assert_error(
        &h,
        id,
        "Local draft delivery failed",
        "retired while intercepted",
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
    for body in ["first body", "second body"] {
        let (id, dispatch) = send(&mut h, body);
        assert!(dispatch.is_none());
        assert_error(&h, id, &format!("@{main} received the draft"), body);
    }
    let received = drafts(&h);
    assert_eq!(received.len(), 2);
    assert!(received[0].ends_with("first body"));
    assert!(received[1].ends_with("second body"));
    control(
        &mut h,
        &main,
        json!({"operation":"forward","source":locator,"target":worker,"purpose":"investigate the incident"}),
    );
    assert!(event_log_events(&h).iter().any(|e|matches!(e,Event::AgentMessageReceived(m) if m.recipient_id==worker && m.delivery_delay.is_none() && m.route_request.is_none() && m.message.body().contains("investigate the incident"))));
    assert!(
        !sink
            .lock()
            .expect("sink")
            .iter()
            .any(|f| matches!(f.frame, HarnessOutputMessage::OutboundInvoke(_)))
    );
    let invoke = send(&mut h, "deliberate fresh send")
        .1
        .expect("authorized native invocation");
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
    assert_eq!(drafts(&h), received);
    h.shutdown().expect("shutdown");
}
