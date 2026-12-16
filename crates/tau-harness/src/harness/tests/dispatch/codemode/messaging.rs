//! Exercise the production handlers through Python against local transports.
use tau_proto::channel_route::*;

use super::*;
use crate::harness::tests::main_agent::seed_test_peer;
use crate::harness::tests::{channel_route as bridge, cli_messaging as cli};

fn messaging(td: &TempDir) -> Harness {
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    h.install_internal_tool_handlers(crate::worker_builtins::builtin_handlers());
    let role = h.config.selected_role.clone();
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .enable_tools
        .extend(
            [
                "exec",
                "session_connect",
                "route",
                "message",
                "channel_action",
                "bridge_send",
            ]
            .map(ToolName::new),
        );
    configure_main_role(&mut h, &role);
    h.ensure_main_agent().expect("main").expect("available");
    h
}

#[test]
fn route_backing_only_is_absent_from_direct_and_nested_surfaces() {
    for mode in [Codemode::Disabled, Codemode::Hybrid, Codemode::ExecOnly] {
        let td = TempDir::new().expect("state");
        let mut h = messaging(&td);
        let main = h.main_agent_id().expect("main").clone();
        h.config.accepted_harness_settings.startup.codemode = mode.into();
        if mode == Codemode::ExecOnly {
            scheme::add_scheme(&mut h, false, false);
            scheme::select(&mut h, &main, "test/scheme");
        }
        let _sink = bridge::connect(&mut h);
        bridge::register_route_backing(&mut h);
        finish_test_agent_context_wait(&mut h, &main);
        h.dispatch_prompt_for_agent(&main, PendingPrompt::user("send".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let name = ToolName::new("bridge_send");
        assert!(!prompt.tools.iter().any(|t| t.name == name));
        assert!(!prompt.system_prompt.contains("bridge_send"));
        assert!(
            h.frozen_tool_spec_for_prompt(&name, &prompt.agent_prompt_id)
                .is_none()
        );
        if mode == Codemode::Disabled {
            h.handle_provider_response_finished(provider_tool_response(
                &prompt,
                "guess",
                "bridge_send",
                CborValue::Map(vec![]),
            ))
            .expect("dispatch");
        } else {
            let code = if mode == Codemode::Hybrid {
                "tools.bridge_send()"
            } else {
                assert_eq!(prompt.model.model.as_str(), "scheme");
                r#"((import-tool "functions" "bridge_send"))"#
            };
            batch(&mut h, &prompt, &[("guess", "main", code)]);
            drive(&mut h, 1);
        }
        assert!(event_log_contains_any_source(
            &h,
            |event| matches!(event, Event::ProviderToolError(error) if error.call_id.as_str() == "guess")
        ));
        assert!(!event_log_contains_any_source(
            &h,
            |event| matches!(event, Event::ToolStarted(call) if call.tool_name == name)
        ));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn cli_reply_consumes_one_address_once() {
    let td = TempDir::new().expect("state");
    let mut h = messaging(&td);
    let prompt = start_exec_prompt(&mut h, true);
    let (connection, mut reader) = cli::caller(&mut h);
    cli::deliver(&mut h, &connection, prompt.agent_id.clone(), true);
    let address = h
        .peer_messaging
        .cli_replies
        .keys()
        .next()
        .expect("CLI address")
        .clone();
    assert_snippet(
        &mut h,
        &prompt,
        &format!(
            r#"
assert isinstance(await tools.session_connect(operation="list"), ToolError)
assert isinstance(await tools.route(), ToolError)
reply = tools.message
address = {address:?}
receipt = await reply(recipient_id=address, message="final")
assert isinstance(receipt, str), receipt
assert isinstance(await reply(recipient_id=address, message="duplicate"), ToolError)
"ok"
"#
        ),
        "ok",
    );
    assert!(matches!(
        reader.read_message().expect("ack"),
        Some(HarnessOutputMessage::CliMessageResult(
            tau_proto::CliMessageResult::Delivered { .. }
        ))
    ));
    assert!(
        matches!(reader.read_message().expect("response"), Some(HarnessOutputMessage::CliMessageResult(tau_proto::CliMessageResult::Response { message })) if message == "final")
    );
    assert!(h.peer_messaging.cli_replies.is_empty());
    h.shutdown().expect("shutdown");
}

#[test]
fn native_attempt_stays_bound_to_its_actor_and_offer_across_snippets() {
    let td = TempDir::new().expect("state");
    let mut h = messaging(&td);
    let main = h.main_agent_id().expect("main").clone();
    let sink = bridge::connect(&mut h);
    bridge::register_route_backing(&mut h);
    let resource = bridge::resource(&main, &["room"], RouteLifetime::Stable);
    bridge::rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::Advertise {
            resource: resource.clone(),
        },
    );
    let mut destination = OutboundDestination {
        key: tau_proto::ObservationId::random(),
        resource,
        requestable: false,
        actions: vec![RouteAction {
            name: "message".into(),
            backing: ToolName::new("bridge_send"),
            options: serde_json::json!({"type":"object","properties":{"mention":{"type":"boolean"}},"additionalProperties":false}),
            modes: vec![AttachmentMode::Upload],
            attachments_only: true,
        }],
    };
    let offer = |d| ChannelRouteOperation::Outbound {
        request: OutboundRequest::Offer {
            destination: Box::new(d),
        },
    };
    let ChannelRouteOutcome::Offered { handle, .. } =
        bridge::rpc(&mut h, &sink, offer(destination.clone()))
    else {
        panic!("offer")
    };
    finish_test_agent_context_wait(&mut h, &main);
    h.dispatch_prompt_for_agent(&main, PendingPrompt::user("send".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    assert_eq!(prompt.agent_id, main);
    assert_exclusive_tools(&prompt, ["exec", "wait", "compact"]);
    batch(
        &mut h,
        &prompt,
        &[(
            "outer",
            "main",
            r#"
room = "!bridge/room"
try:
    import_tool("functions", "bridge_send")
    assert False
except RuntimeError:
    pass
assert await tools.session_connect(operation="list") == []
deny = await tools.route(operation="deny", source="&offline-peer")
assert isinstance(deny, dict), deny
routes = await tools.route()
assert len(routes["assignments"]) == 1, routes
assert routes["resources"], routes
info = await tools.channel_action(destination=room, operation="describe")
assert "backing" not in info[0]["actions"][0], info
assert info[0]["actions"][0]["modes"] == ["upload"], info
files = [{"blob":"0123456789abcdef01234567", "filename":"test.txt", "content_type":"text/plain"}]
assert isinstance(await tools.message(recipient_id=room, attachments=files, attachment_mode="reference"), ToolError)
send = tools.message(recipient_id=room, attachments=files, attachment_mode="upload", options={"mention":True})
await send
"#,
        )],
    );
    lock_loss::pump_until(&mut h, |_| {
        sink.lock()
            .expect("sink")
            .iter()
            .any(|frame| matches!(frame.frame, HarnessOutputMessage::OutboundInvoke(_)))
    });
    // Let Python retain the handle and suspend in wait before interrupting it.
    callback(&mut h);
    h.publish_tool_cancel_request_for(&main, None, "outer".into())
        .expect("cancel wait");
    h.process_tool_cancellation_deadlines(Instant::now());
    lock_loss::pump_until(&mut h, |h| {
        event_log_contains_any_source(
            h,
            |e| matches!(e,Event::ToolCancelled(r) if r.call_id.as_str()=="outer"),
        )
    });
    let next = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &next,
        &[("next", "main", "(await send)['receipt']")],
    );
    callback(&mut h);
    let invokes = sink
        .lock()
        .expect("sink")
        .drain(..)
        .filter_map(|frame| match frame.frame {
            HarnessOutputMessage::OutboundInvoke(i) => Some(i),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(invokes.len(), 1);
    let work = &invokes[0];
    assert_eq!(work.actor.member.agent, main);
    assert_eq!(work.destination, destination.key);
    assert_eq!(work.actor, work.authority);
    assert_eq!(work.arguments.attachment_mode, Some(AttachmentMode::Upload));
    assert_eq!(
        work.arguments.attachments[0].filename.as_deref(),
        Some("test.txt")
    );
    assert_eq!(work.arguments.options["mention"], true);
    let outbound = |request| ChannelRouteOperation::Outbound { request };
    let attempt = work.attempt;
    let admit = || outbound(OutboundRequest::Admit { attempt });
    assert!(matches!(
        bridge::rpc(&mut h, &sink, admit()),
        ChannelRouteOutcome::Updated
    ));
    bridge::rpc(
        &mut h,
        &sink,
        outbound(OutboundRequest::Retire {
            destination: handle,
        }),
    );
    destination.key = tau_proto::ObservationId::random();
    assert!(matches!(
        bridge::rpc(&mut h, &sink, offer(destination)),
        ChannelRouteOutcome::Offered { .. }
    ));
    assert!(matches!(
        bridge::rpc(&mut h, &sink, admit()),
        ChannelRouteOutcome::Rejected { .. }
    ));
    let finish = || {
        outbound(OutboundRequest::Finish {
            attempt,
            receipt: OutboundReceipt::Confirmed(serde_json::json!({"receipt":"sent"})),
        })
    };
    assert!(matches!(
        bridge::rpc(&mut h, &sink, finish()),
        ChannelRouteOutcome::Updated
    ));
    assert!(matches!(
        bridge::rpc(&mut h, &sink, finish()),
        ChannelRouteOutcome::Rejected { .. }
    ));
    assert_eq!(snippet_result_for(&mut h, "next").as_text(), Some("sent"));
    h.shutdown().expect("shutdown");
}

#[test]
fn offline_revocation_settles_after_worker_notice() {
    let td = TempDir::new().expect("state");
    let mut h = messaging(&td);
    let main = h.main_agent_id().expect("main").clone();
    let worker = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let peer = "offline-peer".parse().expect("session");
    seed_test_peer(&mut h, &peer, Some(&worker), false);
    finish_test_agent_context_wait(&mut h, &main);
    h.dispatch_prompt_for_agent(&main, PendingPrompt::user("revoke".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    assert_snippet(
        &mut h,
        &prompt,
        r#"
connect = tools.session_connect
consent = (await connect(operation="list"))[0]
assert len((await tools.route())["assignments"]) == 1
result = await connect(operation="revoke", peer="offline-peer", generation=consent["local"]["generation"])
assert result == {"local":None}, result
assert (await tools.route())["assignments"] == []
"revoked"
"#,
        "revoked",
    );
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::AgentMessageReceived(m) if m.sender_id == main && m.recipient_id == worker)
    ));
    h.shutdown().expect("shutdown");
}
