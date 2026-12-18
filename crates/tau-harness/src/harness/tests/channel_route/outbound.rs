use super::super::dispatch::{event_log_count, tool_error};
use super::*;

pub(super) fn out(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    request: OutboundRequest,
) -> ChannelRouteOutcome {
    rpc(h, sink, ChannelRouteOperation::Outbound { request })
}

pub(super) fn invoke(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    actor: &AgentId,
    name: &str,
    args: serde_json::Value,
) -> Option<Box<OutboundInvoke>> {
    invoke_tracked(h, sink, actor, name, args).1
}

pub(super) fn invoke_tracked(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    actor: &AgentId,
    name: &str,
    args: serde_json::Value,
) -> (ToolCallId, Option<Box<OutboundInvoke>>) {
    let call = AgentToolCall {
        call_ref: None,
        id: tau_proto::ObservationId::random().to_string().into(),
        tool_type: tau_proto::ToolType::Function,
        name: ToolName::new(name),
        arguments: tau_proto::json_to_cbor(&args),
    };
    h.ensure_harness_owned_tool_tracking(actor, &call, &call.name);
    let started = tau_proto::ToolStarted {
        model_visible_name: None,
        call_id: call.id.clone(),
        tool_name: call.name.clone(),
        arguments: call.arguments,
        agent_id: actor.clone(),
        originator: tau_proto::PromptOriginator::User,
        parent_call_id: None,
        invocation_policy: Default::default(),
    };
    assert!(crate::InternalToolHost::new(h).try_handle_channel_route(&started));
    let dispatch = sink
        .lock()
        .expect("sink")
        .drain(..)
        .find_map(|f| match f.frame {
            HarnessOutputMessage::OutboundInvoke(i) => Some(i),
            _ => None,
        });
    (call.id, dispatch)
}

#[test]
fn native_dispatch_inherits_only_the_current_grant_and_pins_each_external_effect() {
    use serde_json::json;
    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    let backing = ToolName::new("bridge_send");
    let mut worker_role = h.config.available_roles["engineer"].clone();
    worker_role.disable_tools = vec![backing.clone()];
    h.config
        .available_roles
        .insert("worker".to_owned(), worker_role);
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .enable_tools = vec![backing.clone()];
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "worker");
    let sink = connect(&mut h);
    register_route_backing(&mut h);
    assert!(
        h.resolve_enabled_tool_spec_for_agent(&backing, &main)
            .is_none()
    );
    assert!(
        h.resolve_enabled_tool_spec_for_agent(&backing, &worker)
            .is_none()
    );
    let channel = resource(&main, &["infra"], RouteLifetime::Stable);
    let topic = resource(&main, &["infra", "builds"], RouteLifetime::Stable);
    rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::Advertise {
            resource: channel.clone(),
        },
    );
    let offer_on = |h: &mut Harness, sink: &Arc<Mutex<Vec<RoutedFrame>>>, resource, requestable| {
        let destination = OutboundDestination {
            key: tau_proto::ObservationId::random(),
            resource,
            requestable,
            actions: vec![RouteAction {
                name: "message".into(),
                backing: backing.clone(),
                options: json!({"type":"object","properties":{"mention":{"type":"boolean"}},"additionalProperties":false}),
                modes: vec![],
                attachments_only: false,
            }],
        };
        let outcome = out(
            h,
            sink,
            OutboundRequest::Offer {
                destination: Box::new(destination),
            },
        );
        match outcome {
            ChannelRouteOutcome::Offered { address, .. } => Ok(address),
            ChannelRouteOutcome::Rejected { reason } => Err(reason),
            _ => panic!("unexpected offer result"),
        }
    };
    let offer = |h: &mut Harness, resource, requestable| offer_on(h, &sink, resource, requestable);
    let source = crate::test_connection_id("bridge");
    h.runtime_io
        .bus
        .set_protocol_version(&source, tau_proto::ProtocolVersion::new(29, 22));
    assert_eq!(
        offer(&mut h, topic.clone(), true).expect_err("older bridge cannot expose the locator"),
        "requestable native offers require protocol 29.23"
    );
    offer(
        &mut h,
        resource(&main, &["legacy"], RouteLifetime::Stable),
        false,
    )
    .expect("legacy ordinary offer");
    h.runtime_io
        .bus
        .set_protocol_version(&source, tau_proto::PROTOCOL_VERSION);
    for peer in [
        "bridge/infra",
        "&bridge/infra",
        "bridge/@infra",
        "&bridge/@infra",
    ] {
        assert!(!Harness::native_message_address(peer));
    }
    assert!(Harness::native_message_address("!route:bridge/infra"));
    assert!(Harness::native_message_address("!bridge/infra"));
    assert!(Harness::native_message_address("!cli-bridge/infra"));
    assert!(!Harness::native_message_address("!cli-final"));
    let locator = topic.locator.to_string();
    let address = offer(&mut h, topic.clone(), true).expect("public offer");
    let other = offer(
        &mut h,
        resource(&main, &["elsewhere"], RouteLifetime::Stable),
        false,
    )
    .expect("private offer");
    let msg = |address: &str| json!({"recipient_id":address,"message":"body"});
    let latest_error = |h: &Harness| {
        event_log_events(h)
            .into_iter()
            .rev()
            .find_map(|e| {
                if let Event::ToolError(error) = e {
                    Some(error.message.clone())
                } else {
                    None
                }
            })
            .expect("tool error")
    };
    assert!(invoke(&mut h, &sink, &worker, "message", msg(&address)).is_none());
    assert!(invoke(&mut h, &sink, &worker, "message", msg(&locator)).is_none());
    let public_error = latest_error(&h);
    offer(&mut h, topic.clone(), false)
        .expect_err("a private duplicate cannot intercept the public locator");
    assert!(invoke(&mut h, &sink, &worker, "message", msg(&locator)).is_none());
    assert_eq!(latest_error(&h), public_error);
    control(
        &mut h,
        &main,
        json!({"operation":"assign","purpose":"Triage incoming reports","source":format!("!route:{}", channel.locator),"target":worker}),
    );
    let (denied, dispatch) = invoke_tracked(&mut h, &sink, &worker, "message", msg(&other));
    assert!(dispatch.is_none());
    let assert_error_display = |h: &Harness, call: &ToolCallId, recipient, reason| {
        let error = event_log_events(h)
            .into_iter()
            .find_map(|e| match e {
                Event::ToolError(error) if error.call_id == *call => Some(error),
                _ => None,
            })
            .expect("native tool error");
        assert!(error.message.contains(reason), "{}", error.message);
        let display = error.display.expect("native error display");
        assert_eq!(display.args, recipient);
        assert_eq!(display.stats.bytes, Some(4));
        assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
        assert!(display.status_text.is_empty());
        assert_eq!(display.parent_call_id, None);
    };
    assert_error_display(&h, &denied, other.as_str(), "no authorized outbound");
    assert!(!event_log_events(&h).iter().any(|e| matches!(e,
        Event::AgentMessageReceived(m) if m.sender_id == worker && m.recipient_id == main
    )));
    assert_eq!(other, "!bridge/elsewhere");
    let main_send = invoke(&mut h, &sink, &main, "message", msg(&other))
        .expect("private ordinary owner; bare spelling is a peer address");
    assert_eq!(main_send.actor.member.agent, main);
    let legacy = invoke(
        &mut h,
        &sink,
        &main,
        "message",
        msg("!route:bridge/elsewhere"),
    )
    .expect("legacy native spelling");
    assert_eq!(legacy.destination, main_send.destination);
    for (field, value) in [
        ("delivery_delay", json!({"secs":0,"nanos":0})),
        ("options", json!({"mention":"yes"})),
        ("options", json!({"destination":"elsewhere"})),
        ("attachments", json!([{"blob":"0123456789abcdef01234567"}])),
    ] {
        let mut args = msg(&address);
        args[field] = value;
        assert!(invoke(&mut h, &sink, &worker, "message", args).is_none());
    }
    let work =
        invoke(&mut h, &sink, &worker, "message", msg(&locator)).expect("inherited native send");
    assert_eq!(work.actor.member.agent, worker);
    assert_eq!(work.authority.member.agent, main);
    // A private exact resource can use a covering grant without being
    // advertised.
    let private = resource(&main, &["infra", "private"], RouteLifetime::Stable);
    let private_locator = private.locator.to_string();
    offer(&mut h, private, false).expect("private offer");
    let private_send = invoke(&mut h, &sink, &worker, "message", msg(&private_locator))
        .expect("authorized private send");
    assert_ne!(private_send.destination, work.destination);
    assert_eq!(private_send.assignment, work.assignment);
    assert!(
        invoke(
            &mut h,
            &sink,
            &worker,
            "message",
            msg("bridge/infra/unoffered")
        )
        .is_none()
    );
    let address_send = invoke(&mut h, &sink, &worker, "message", msg(&address))
        .expect("canonical resource address");
    assert_eq!(address_send.destination, work.destination);
    offer(&mut h, topic, true).expect_err("only one live offer per locator");
    h.handle_extension_event(
        "bridge",
        TestProtocolItem::Event(Event::ToolErrorReported(tool_error(
            work.call_id.as_str(),
            "message",
            "legacy terminal",
        ))),
    )
    .expect("intake");
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|e| matches!(e,Event::ToolError(error) if error.call_id==work.call_id))
    );
    let check = || OutboundRequest::Admit {
        attempt: work.attempt,
    };
    let confirmed =
        invoke(&mut h, &sink, &worker, "message", msg(&address)).expect("second native send");
    let sent = |actor: &AgentId| ChannelRouteOperation::PublishSent {
        attempt: confirmed.attempt,
        report: Box::new(tau_proto::MessageSent::new(
            tau_proto::RawMessagePublisherId::new("bridge"),
            tau_proto::MessageAgentTarget::new(actor.as_str()),
            tau_proto::MessageFactId::new("native-post"),
            None,
            None,
            "confirmed post",
        )),
    };
    assert_eq!(
        rpc(&mut h, &sink, sent(&worker)),
        ChannelRouteOutcome::Unknown
    );
    assert_eq!(
        out(
            &mut h,
            &sink,
            OutboundRequest::Admit {
                attempt: confirmed.attempt
            }
        ),
        ChannelRouteOutcome::Updated
    );
    assert_eq!(
        rpc(&mut h, &sink, sent(&main)),
        ChannelRouteOutcome::Unknown
    );
    assert_eq!(out(&mut h, &sink, check()), ChannelRouteOutcome::Updated);
    let admit_subject = |path: &[&str]| OutboundRequest::AdmitSubject {
        attempt: work.attempt,
        scope: resource(&main, path, RouteLifetime::Stable).scope,
    };
    assert_eq!(
        out(
            &mut h,
            &sink,
            admit_subject(&["infra", "builds", "artifact"])
        ),
        ChannelRouteOutcome::Updated
    );
    assert!(matches!(
        out(&mut h, &sink, admit_subject(&["elsewhere"])),
        ChannelRouteOutcome::Rejected { .. }
    ));
    h.config
        .tool_policy
        .canonical_main_only
        .push(backing.clone());
    assert!(matches!(
        out(&mut h, &sink, check()),
        ChannelRouteOutcome::Rejected { .. }
    ));
    h.config.tool_policy.canonical_main_only.clear();
    let role = h.config.available_roles.get_mut("engineer").expect("role");
    role.enable_tools.clear();
    role.enable_tool_tags = serde_json::from_str(r#"["tau:*"]"#).expect("tag pattern");
    assert!(invoke(&mut h, &sink, &main, "message", msg(&address)).is_none());
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .enable_tool_tags
        .clear();
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .disable_tools
        .push(backing.clone());
    assert!(matches!(
        out(&mut h, &sink, check()),
        ChannelRouteOutcome::Rejected { .. }
    ));
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .enable_tools
        .push(backing.clone());
    control(
        &mut h,
        &main,
        json!({"operation":"clear","generation":work.assignment.expect("delegation")}),
    );
    assert!(matches!(
        out(&mut h, &sink, check()),
        ChannelRouteOutcome::Rejected { .. }
    ));
    control(
        &mut h,
        &main,
        json!({"operation":"assign","purpose":"Triage incoming reports","source":channel.locator,"target":worker}),
    );
    assert!(matches!(
        out(&mut h, &sink, check()),
        ChannelRouteOutcome::Rejected { .. }
    ));
    let finish = || OutboundRequest::Finish {
        attempt: work.attempt,
        receipt: OutboundReceipt::Unknown("native response lost".into()),
    };
    // Already-admitted native output remains attributable after clear and
    // reassignment. The fact is separate from the tool terminal.
    let ChannelRouteOutcome::Published {
        observation,
        witness: Some(base),
    } = rpc(&mut h, &sink, sent(&worker))
    else {
        panic!("confirmed sent")
    };
    assert_eq!(base.kind, NativeBaseKind::Sent);
    assert_eq!(base.observation, observation);
    assert_eq!(base.endpoint, confirmed.actor);
    assert_eq!(
        rpc(&mut h, &sink, sent(&worker)),
        ChannelRouteOutcome::Unknown
    );
    assert_eq!(
        out(
            &mut h,
            &sink,
            OutboundRequest::Finish {
                attempt: confirmed.attempt,
                receipt: OutboundReceipt::Confirmed(json!({"id":"native-post"}))
            }
        ),
        ChannelRouteOutcome::Updated
    );
    let terminal = event_log_events(&h)
        .into_iter()
        .find_map(|e| match e {
            Event::ToolResultDisplay(r) if r.call_id == confirmed.call_id => r.display,
            _ => None,
        })
        .expect("native send terminal display");
    assert_eq!(terminal.args, address);
    assert_eq!(terminal.stats.bytes, Some(4));
    assert_eq!(terminal.status_text, "ok");
    assert_eq!(terminal.parent_call_id, None);
    let mut reaction = tau_proto::MessageReactionAdded::new(
        tau_proto::RawMessagePublisherId::new("bridge"),
        tau_proto::MessageAgentTarget::new(worker.as_str()),
        tau_proto::MessageFactRef {
            publisher_extension_id: tau_proto::RawMessagePublisherId::new("bridge"),
            message_id: base.message_id.clone(),
        },
        None,
        None,
        "+1",
    );
    reaction.delivery_delay = Some(Duration::MAX);
    assert!(matches!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::PublishMutation {
                base: base.clone(),
                report: Box::new(NativeMutation::ReactionAdded(reaction))
            }
        ),
        ChannelRouteOutcome::Published { witness: None, .. }
    ));
    assert!(matches!(
        rpc(&mut h, &sink, super::facts::edit(&base, "not a reaction")),
        ChannelRouteOutcome::Rejected { .. }
    ));
    for (agent, count) in [(&worker, 1), (&main, 0)] {
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(agent.as_str())
            .expect("recipient journal");
        assert_eq!(records.iter().filter(|r| matches!(&r.event,Event::MessageSent(m) if m.message_id == base.message_id && r.observation_id == observation)).count(),count);
        assert_eq!(records.iter().filter(|r| matches!(&r.event,Event::MessageReactionAdded(m) if m.target.message_id == base.message_id)).count(),count);
        assert!(!records.iter().any(
            |r| matches!(&r.event,Event::MessageDelivered(m) if m.message_id == base.message_id)
        ));
    }
    assert_eq!(out(&mut h, &sink, finish()), ChannelRouteOutcome::Updated);
    assert!(matches!(
        out(&mut h, &sink, finish()),
        ChannelRouteOutcome::Rejected { .. }
    ));
    assert_error_display(&h, &work.call_id, locator.as_str(), "unknown:");
    // A reconnect loses the offer. Re-offering the exact path restores
    // ordinary sends without any intervening inbound delivery.
    h.handle_disconnect(&source);
    let sink = connect(&mut h);
    register_route_backing(&mut h);
    assert!(invoke(&mut h, &sink, &main, "message", msg(&address)).is_none());
    offer_on(
        &mut h,
        &sink,
        resource(&main, &["infra", "builds"], RouteLifetime::Stable),
        false,
    )
    .expect("fresh offer");
    assert!(invoke(&mut h, &sink, &main, "message", msg(&address)).is_some());
    h.shutdown().expect("shutdown");
}

/// Legacy actor-bound offers have no supported operations. Reject only the
/// request; the bridge can immediately offer the same locator and native key.
#[test]
fn legacy_restricted_offer_does_not_disconnect_or_claim_the_resource() {
    use serde_json::json;
    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(dir.path()).expect("launch");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let sink = connect(&mut h);
    let source = crate::test_connection_id("bridge");
    let actor = h.route_endpoint(&main).expect("endpoint");
    let mut frame = json!({
        "message":"channel_route_request", "payload":{
            "session_id":h.session_runtime.current_session_id, "request_id":"old",
            "operation":{"kind":"outbound", "request":{"operation":"offer", "destination":{
                "resource": resource(&main, &["room"], RouteLifetime::Stable),
                "key":tau_proto::ObservationId::random(), "requestable":false,
                "actions":[{"name":"message", "backing":"bridge_send", "options":{"type":"object", "additionalProperties":false}, "modes":[], "attachments_only":false}],
                "reply":{"actor": actor, "assignment":null}
            }}}
        }
    });
    let mut stream = tau_proto::encode_message_to_vec(&frame).expect("restricted frame");
    frame["payload"]["request_id"] = json!("ordinary");
    frame["payload"]["operation"]["request"]["destination"]["reply"] = json!(null);
    stream.extend(tau_proto::encode_message_to_vec(&frame).expect("ordinary frame"));
    let mut reader = stream.as_slice();
    for (expected, restricted) in [("old", true), ("ordinary", false)] {
        let input: HarnessInputMessage =
            tau_proto::decode_message(&mut reader).expect("reader stays connected");
        h.handle_extension_message(&source, input)
            .expect("dispatch");
        let receipt = sink
            .lock()
            .expect("sink")
            .drain(..)
            .find_map(|f| match f.frame {
                HarnessOutputMessage::ChannelRouteResult(r) if r.request_id == expected => {
                    Some(r.outcome)
                }
                _ => None,
            })
            .expect("correlated receipt");
        if restricted {
            assert!(matches!(receipt, ChannelRouteOutcome::Rejected { .. }));
        } else {
            assert!(matches!(receipt, ChannelRouteOutcome::Offered { .. }));
        }
    }
}

/// Canonical advice requires the exact bridge offer, backing and public tool.
/// A retry after losing that grant preserves the first accepted snapshot.
#[test]
fn message_options_snapshot_only_an_authorized_native_send() {
    use serde_json::json;
    use tau_proto::MessageAcceptanceOutcome::Accepted;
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
    let channel = resource(&main, &["infra"], RouteLifetime::Stable);
    let ChannelRouteOutcome::Ordinary {
        connection,
        endpoint,
    } = rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::SelectFresh {
            resource: channel.clone(),
        },
    )
    else {
        panic!("owner")
    };
    let options = json!({"type":"object","properties":{
        "thread":{"type":"string","description":"not guidance"},
        "reply_to":{"type":"string"},
        "unsafe\nname":{}, "disabled":false
    },"additionalProperties":false});
    let action = |name: &str, options| RouteAction {
        name: name.into(),
        backing: backing.clone(),
        options,
        modes: vec![],
        attachments_only: false,
    };
    let destination = OutboundDestination {
        key: tau_proto::ObservationId::random(),
        resource: channel.clone(),
        requestable: true,
        actions: vec![
            action("message", options),
            action(
                "react",
                json!({"type":"object","properties":{"emoji":{}},"additionalProperties":false}),
            ),
        ],
    };
    assert!(matches!(
        out(
            &mut h,
            &sink,
            OutboundRequest::Offer {
                destination: Box::new(destination)
            }
        ),
        ChannelRouteOutcome::Offered { .. }
    ));
    let report = |id: &str| {
        let mut report = native_report(&channel, &endpoint, tau_proto::MessageFactId::new(id));
        report.publisher_extension_id = tau_proto::RawMessagePublisherId::new("bridge");
        report.message_options = vec!["spoof".into()];
        report
    };
    let emit =
        |h: &mut Harness, report: tau_proto::MessageDelivered<tau_proto::RawMessagePublisherId>| {
            let id = report.message_id.clone();
            h.handle_extension_message(
                &connection,
                HarnessInputMessage::emit(Event::MessageDeliveredReported(report)),
            )
            .expect("report");
            event_log_events(h)
                .into_iter()
                .rev()
                .find_map(|e| match e {
                    Event::MessageDelivered(m) if m.message_id == id => {
                        Some(m.message_options.clone())
                    }
                    _ => None,
                })
                .expect("canonical")
        };
    assert!(emit(&mut h, report("no-backing")).is_empty());
    register_route_backing(&mut h);
    let mut other = report("other");
    other.source_locator = Some("bridge/infra/other".parse().expect("child"));
    assert!(emit(&mut h, other).is_empty());
    let mut unassigned = report("unassigned");
    unassigned.agent_id = tau_proto::MessageAgentTarget::new(worker.as_str());
    assert!(emit(&mut h, unassigned).is_empty());
    assert_eq!(emit(&mut h, report("authorized")), ["reply_to", "thread"]);
    rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::Advertise {
            resource: channel.clone(),
        },
    );
    control(
        &mut h,
        &main,
        json!({"operation":"assign","purpose":"Triage","source":channel.locator,"target":worker}),
    );
    let mut delegated = report("delegated");
    delegated.agent_id = tau_proto::MessageAgentTarget::new(worker.as_str());
    assert_eq!(emit(&mut h, delegated), ["reply_to", "thread"]);

    // The independent grant wins over the scoped offer, even for an
    // unassigned worker, but only at a single unqualified alias.
    h.tool_routing
        .registry
        .register(&connection, direct_spec("bridge_send"));
    let mut direct = report("direct");
    direct.agent_id = tau_proto::MessageAgentTarget::new(worker.as_str());
    assert_eq!(emit(&mut h, direct), ["reply_to"]);
    let mut restricted = report("read-only");
    restricted.read_only = true;
    assert!(emit(&mut h, restricted).is_empty());
    let mut child = report("child");
    child.source_locator = Some("bridge/infra/thread:id".parse().expect("locator"));
    assert!(emit(&mut h, child).is_empty());
    let mut qualified = report("qualified");
    qualified.source_locator = Some("bridge/dm:infra".parse().expect("locator"));
    assert!(emit(&mut h, qualified).is_empty());
    register_route_backing(&mut h);

    // An inactive target must not emit or throttle a warning on a passive
    // check. The next real lookup should still report the inactive route.
    let observer =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    h.agent_runtime.agent_registry.roster_loaded.remove(&worker);
    let warnings = |h: &Harness| {
        event_log_count(
            h,
            |e| matches!(e, Event::HarnessNotice(n) if n.message.contains("Channel route") && n.message.contains("inactive")),
        )
    };
    let mut inactive = report("inactive");
    inactive.agent_id = tau_proto::MessageAgentTarget::new(observer.as_str());
    assert!(emit(&mut h, inactive).is_empty());
    assert_eq!(warnings(&h), 0);
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::SelectFresh {
                resource: channel.clone()
            }
        ),
        ChannelRouteOutcome::Inactive
    );
    assert_eq!(warnings(&h), 1);
    assert_eq!(
        submit_report(
            &mut h,
            &sink,
            &connection,
            &endpoint,
            None,
            report("accepted")
        )
        .outcome,
        Accepted { duplicate: false }
    );
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .disable_tools
        .push(ToolName::new("message"));
    assert!(emit(&mut h, report("no-public-tool")).is_empty());
    assert_eq!(
        submit_report(
            &mut h,
            &sink,
            &connection,
            &endpoint,
            None,
            report("accepted")
        )
        .outcome,
        Accepted { duplicate: true }
    );
    let snapshots = event_log_events(&h)
        .into_iter()
        .filter_map(|e| match e {
            Event::MessageDelivered(m) if m.idempotent_acceptance => {
                Some(m.message_options.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(snapshots, [["reply_to", "thread"]]);
}
