//! Exercise the production handlers through Python against local transports.
use tau_proto::channel_route::*;

use super::*;
use crate::harness::tests::main_agent::seed_test_peer;
use crate::harness::tests::{channel_route as bridge, cli_messaging as cli};

// Run each mode independently so Nextest can schedule the separate harness
// boots across workers and report which dispatch surface fails.
#[test]
fn direct_control_and_session_discovery_rows_keep_their_identity() {
    assert_control_and_session_discovery_rows(Codemode::Disabled);
}

#[test]
fn hybrid_control_and_session_discovery_rows_keep_their_identity() {
    assert_control_and_session_discovery_rows(Codemode::Hybrid);
}

#[test]
fn exec_only_control_and_session_discovery_rows_keep_their_identity() {
    assert_control_and_session_discovery_rows(Codemode::ExecOnly);
}

/// The real provider-to-harness dispatch and Python worker paths emit the same
/// complete row for each call; only the nested path adds a parent.
fn assert_control_and_session_discovery_rows(mode: Codemode) {
    use serde_json::json;

    let bounded_query = format!("{}…", "界".repeat(23));
    for (tool, args, verb, subject, failed) in [
        (
            "route",
            json!({"operation":"deny","source":"&offline-peer"}),
            "deny",
            "inbound &offline-peer",
            false,
        ),
        (
            "route",
            json!({"operation":"assign","source":"!bridge/missing","target":"@missing","purpose":"private purpose"}),
            "assign",
            "!bridge/missing",
            true,
        ),
        (
            "session_connect",
            json!({"operation":"list"}),
            "list",
            "",
            false,
        ),
        (
            "session_connect",
            json!({"operation":"inspect","peer":"&offline-peer"}),
            "inspect",
            "&offline-peer",
            true,
        ),
        (
            "session_connect",
            json!({"operation":"revoke","peer":"&offline-peer"}),
            "revoke",
            "&offline-peer",
            true,
        ),
        (
            "session_list",
            json!({"query":"café\u{202e}fixture","limit":1}),
            "",
            "café�fixture ≤1",
            false,
        ),
        ("session_list", json!({}), "", "", false),
        ("session_list", json!({"query":"nix"}), "", "nix", false),
        (
            "session_list",
            json!({"query":"","limit":2}),
            "",
            "≤2",
            false,
        ),
        (
            "session_list",
            json!({"query":"界".repeat(30),"limit":50}),
            "",
            bounded_query.as_str(),
            false,
        ),
        (
            "channel_action",
            json!({"operation":"topic_status","destination":"!route:bridge/room"}),
            "topic_status",
            "!bridge/room",
            false,
        ),
        (
            "channel_action",
            json!({"operation":"topic_status","destination":"!bridge/room"}),
            "topic_status",
            "!bridge/room",
            true,
        ),
        (
            "channel_action",
            json!({"operation":"describe","destination":"!bridge/missing"}),
            "describe",
            "!bridge/missing",
            true,
        ),
    ] {
        let td = TempDir::new().expect("state");
        let mut h = messaging(&td);
        h.config.accepted_harness_settings.startup.codemode = mode.into();
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("role")
            .enable_tools
            .push(ToolName::new("session_list"));
        let main = h.main_agent_id().expect("main").clone();
        let sink = bridge::connect(&mut h);
        if verb == "topic_status" {
            bridge::register_route_backing(&mut h);
            let offered = bridge::rpc(
                &mut h,
                &sink,
                ChannelRouteOperation::Outbound {
                    request: OutboundRequest::Offer {
                        destination: Box::new(OutboundDestination {
                            key: tau_proto::ObservationId::random(),
                            resource: bridge::resource(&main, &["room"], RouteLifetime::Stable),
                            requestable: false,
                            actions: vec![RouteAction {
                                name: verb.into(),
                                backing: ToolName::new("bridge_send"),
                                options: json!({"type":"object","additionalProperties":false}),
                                modes: vec![],
                                attachments_only: false,
                            }],
                        }),
                    },
                },
            );
            assert!(matches!(offered, ChannelRouteOutcome::Offered { .. }));
        }
        finish_test_agent_context_wait(&mut h, &main);
        h.dispatch_prompt_for_agent(&main, PendingPrompt::user("control".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let parent = (mode != Codemode::Disabled).then_some("outer");
        if parent.is_some() {
            let kwargs = args
                .as_object()
                .expect("object")
                .iter()
                .map(|(key, val)| format!("{key}={val}"))
                .collect::<Vec<_>>()
                .join(", ");
            let code = format!(
                "value = await tools.{tool}({kwargs})\nassert isinstance(value, ToolError) == {expect}\nprint('ok', end='')",
                expect = if failed { "True" } else { "False" }
            );
            batch(&mut h, &prompt, &[("outer", "main", &code)]);
        } else {
            assert!(prompt.tools.iter().any(|spec| spec.name.as_str() == tool));
            h.handle_provider_response_finished(provider_tool_response(
                &prompt,
                "direct",
                tool,
                tau_proto::json_to_cbor(&args),
            ))
            .expect("dispatch");
        }

        let assert_display = |display: &tau_proto::ToolUseState| {
            assert_eq!(display.mode, verb);
            assert_eq!(display.args, subject);
            assert_eq!(
                display.parent_call_id.as_ref().map(ToolCallId::as_str),
                parent
            );
            if tool == "route" && failed {
                assert_eq!(display.info_chips, ["@missing"]);
            }
        };
        let find_progress = |h: &Harness| {
            event_log_events(h).into_iter().find_map(|e| match e {
                Event::ToolProgress(p) if p.tool_name.as_str() == tool => Some(p),
                _ => None,
            })
        };
        lock_loss::pump_until(&mut h, |h| find_progress(h).is_some());
        let progress = find_progress(&h).expect("progress");
        let display = progress.display.expect("pending row");
        assert_display(&display);
        assert_eq!(display.status, tau_proto::ToolUseStatus::InProgress);
        assert_eq!(display.status_text, tau_proto::PROGRESS_INDICATOR_TEXT);
        assert!(progress.message.is_none() && progress.progress.is_none());
        let call_id = progress.call_id;
        let find_terminal = |h: &Harness| {
            event_log_events(h).into_iter().find(|e| match e {
                Event::ProviderToolResult(r) => r.call_id == call_id,
                Event::ProviderToolError(e) => e.call_id == call_id,
                _ => false,
            })
        };
        if verb == "topic_status" {
            let invoke = sink
                .lock()
                .expect("sink")
                .iter()
                .find_map(|record| match &record.frame {
                    HarnessOutputMessage::OutboundInvoke(invoke) => Some(invoke.clone()),
                    _ => None,
                })
                .expect("forwarded native action");
            assert_eq!(invoke.call_id, call_id);
            assert!(find_terminal(&h).is_none(), "receipt not yet supplied");
            assert_eq!(
                bridge::rpc(
                    &mut h,
                    &sink,
                    ChannelRouteOperation::Outbound {
                        request: OutboundRequest::Finish {
                            attempt: invoke.attempt,
                            receipt: if failed {
                                OutboundReceipt::Refused(json!("fixture refusal"))
                            } else {
                                OutboundReceipt::Confirmed(json!({"open":true}))
                            },
                        },
                    },
                ),
                ChannelRouteOutcome::Updated
            );
        }
        if parent.is_some() {
            assert_snippet_result(&mut h, "ok");
        }
        lock_loss::pump_until(&mut h, |h| find_terminal(h).is_some());
        match (failed, find_terminal(&h).expect("terminal")) {
            (false, Event::ProviderToolResult(result)) => {
                let display = result.display.expect("success row");
                assert_display(&display);
                assert_eq!(display.status, tau_proto::ToolUseStatus::Success);
                assert_eq!(display.status_text, "ok");
                if tool == "session_list" || tool == "session_connect" {
                    assert_eq!(display.stats.matches, Some(0));
                }
            }
            (true, Event::ProviderToolError(error)) => {
                if verb == "revoke" {
                    assert!(error.message.contains("local.generation from list"));
                }
                let display = error.display.expect("failure row");
                assert_display(&display);
                assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
            }
            (_, terminal) => panic!("{mode:?} {tool} {verb}: unexpected terminal {terminal:?}"),
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn rejected_native_action_keeps_its_operation_and_destination() {
    let td = TempDir::new().expect("state");
    let mut h = messaging(&td);
    h.config.accepted_harness_settings.startup.codemode = Codemode::Disabled.into();
    let main = h.main_agent_id().expect("main").clone();
    finish_test_agent_context_wait(&mut h, &main);
    h.dispatch_prompt_for_agent(&main, PendingPrompt::user("describe".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(provider_tool_response(
        &prompt,
        "invalid",
        "channel_action",
        tau_proto::json_to_cbor(&serde_json::json!({
            "destination": "!bridge/room",
            "operation": "describe",
            "options": "invalid option payload",
        })),
    ))
    .expect("rejection");
    let events = event_log_events(&h);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ToolStarted(start) if start.call_id.as_str() == "invalid"))
    );
    let error = events
        .iter()
        .find_map(|e| match e {
            Event::ProviderToolError(error) if error.call_id.as_str() == "invalid" => Some(error),
            _ => None,
        })
        .expect("schema error");
    assert!(error.message.contains("invalid arguments"));
    let display = error.display.as_ref().expect("schema rejection row");
    assert_eq!(display.mode, "describe");
    assert_eq!(display.args, "!bridge/room");
    assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
    assert!(display.status_text.is_empty());
    h.shutdown().expect("shutdown");
}

pub(super) fn messaging(td: &TempDir) -> Harness {
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    enable_messaging(&mut h);
    h
}

fn enable_messaging(h: &mut Harness) {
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
    configure_main_role(h, &role);
    h.ensure_main_agent().expect("main").expect("available");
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
    assert_ne!(h.main_agent_id(), Some(&prompt.agent_id));
    let outer = ToolCallId::new("stale-control-list");
    h.prompt_coordination
        .prompt_runtime
        .record_tool_call_prompt(outer.clone(), prompt.agent_prompt_id.clone());
    for name in ["route", "session_connect"] {
        assert!(
            !prompt
                .system_prompt
                .lines()
                .any(|line| line.starts_with(&format!("{name}(")))
        );
        let spec = h
            .tool_routing
            .registry
            .resolve_provider(name)
            .expect("control registered")
            .tool
            .clone();
        h.prompt_coordination
            .prompt_runtime
            .tool_specs
            .get_mut(&prompt.agent_prompt_id)
            .expect("frozen tools")
            .push(spec);
        assert!(matches!(
            h.exec_target(&prompt.agent_id, &outer, &ToolName::new(name)),
            Err("tool unavailable inside exec")
        ));
    }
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
reply = tools.message
address = {address:?}
assert isinstance(await reply(recipient_id=address, message="  "), ToolError)
receipt = await reply(recipient_id=address, message="final")
assert isinstance(receipt, str), receipt
assert isinstance(await reply(recipient_id=address, message="duplicate"), ToolError)
print("ok", end='')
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
fn shell_batch_checks_exit_and_truncation_before_messaging() {
    let td = TempDir::new().expect("state");
    let mut h = real_shell_harness(td.path(), Codemode::ExecOnly);
    enable_messaging(&mut h);
    let prompt = start_exec_prompt(&mut h, true);
    let (connection, mut reader) = cli::caller(&mut h);
    cli::deliver(&mut h, &connection, prompt.agent_id.clone(), true);
    let address = h
        .peer_messaging
        .cli_replies
        .keys()
        .next()
        .expect("CLI address");
    let code = format!(
        r#"
import asyncio
failed, clipped = await asyncio.gather(
    tools.exec_command(cmd="exit 7", stream=False),
    tools.exec_command(cmd="printf '%01048577d' 1", stream=False),
)
assert not isinstance(failed, ToolError) and not isinstance(clipped, ToolError)
assert failed['shell_process_facts']['exit_code'] == 7 and not failed['truncated']
assert clipped['shell_process_facts']['exit_code'] == 0 and clipped['truncated']
receipt = await tools.message(recipient_id={address:?}, message="exit 7; output clipped")
assert isinstance(receipt, str), receipt
print('sent', end='')
"#
    );
    assert_snippet(&mut h, &prompt, &code, "sent");
    assert!(matches!(
        reader.read_message().expect("ack"),
        Some(HarnessOutputMessage::CliMessageResult(
            tau_proto::CliMessageResult::Delivered { .. }
        ))
    ));
    assert!(
        matches!(reader.read_message().expect("response"), Some(HarnessOutputMessage::CliMessageResult(tau_proto::CliMessageResult::Response { message })) if message == "exit 7; output clipped")
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn cli_schema_counts_blank_tool_replies_as_attempts() {
    let td = TempDir::new().expect("state");
    let mut h = messaging(&td);
    let prompt = start_exec_prompt(&mut h, true);
    let (connection, mut reader) = cli::caller(&mut h);
    cli::deliver_with_schema(
        &mut h,
        &connection,
        prompt.agent_id.clone(),
        true,
        Some("true".to_owned()),
    );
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
for text in ["", " ", "\t"]:
    error = await tools.message(recipient_id={address:?}, message=text)
    assert isinstance(error, ToolError), error
assert "after 3 attempts" in error.details, error
print("ok", end='')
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
    for expected in 1..=2 {
        assert_eq!(
            reader.read_message().expect("progress"),
            Some(HarnessOutputMessage::CliMessageResult(
                tau_proto::CliMessageResult::CorrectionRequested {
                    correction: expected
                }
            ))
        );
    }
    assert!(matches!(reader.read_message().expect("failure"),
        Some(HarnessOutputMessage::CliMessageResult(tau_proto::CliMessageResult::ResponseFailed { reason })) if reason.contains("after 3 attempts")));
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
    assert_exclusive_tools(&prompt, ["exec", "wait"]);
    assert!(prompt.system_prompt.contains("look up =channel_action"));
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
send = tools.message(recipient_id=room, message="café\n☕", attachments=files, attachment_mode="upload", options={"mention":True})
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
        &[("next", "main", "print((await send)['receipt'], end='')")],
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
    let assert_message_display = |display: &tau_proto::ToolUseState, status_text| {
        assert_eq!(display.args, "!bridge/room");
        assert_eq!(display.stats.lines, Some(2));
        assert_eq!(display.stats.bytes, Some(9));
        assert_eq!(display.status_text, status_text);
        assert_eq!(
            display.parent_call_id.as_ref().map(ToolCallId::as_str),
            Some("outer"),
        );
    };
    let progress = event_log_events(&h)
        .into_iter()
        .find_map(|e| match e {
            Event::ToolProgress(p) if p.call_id == work.call_id => p.display,
            _ => None,
        })
        .expect("native send progress display before bridge receipt");
    assert_message_display(&progress, tau_proto::PROGRESS_INDICATOR_TEXT);
    assert_eq!(progress.status, tau_proto::ToolUseStatus::InProgress);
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
    let terminal = event_log_events(&h)
        .into_iter()
        .find_map(|e| match e {
            Event::ToolResultDisplay(r) if r.call_id == work.call_id => r.display,
            _ => None,
        })
        .expect("native send terminal display");
    assert_message_display(&terminal, "ok");
    assert_eq!(terminal.status, tau_proto::ToolUseStatus::Success);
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
print("revoked", end='')
"#,
        "revoked",
    );
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::AgentMessageReceived(m) if m.sender_id == main && m.recipient_id == worker)
    ));
    let events = event_log_events(&h);
    let [listed, _revoked] = nested_calls(&h, "outer", "session_connect")
        .try_into()
        .expect("list and revoke");
    let count = events.iter().find_map(|e| match e {
        Event::ProviderToolResult(result) if result.call_id == listed => {
            result.display.as_ref().and_then(|d| d.stats.matches)
        }
        _ => None,
    });
    assert_eq!(count, Some(1));
    let display = events
        .iter()
        .find_map(|e| match e {
            Event::ProviderToolResult(result) => result
                .display
                .as_ref()
                .filter(|display| display.mode == "revoke"),
            _ => None,
        })
        .expect("revocation terminal row after worker notice");
    assert_eq!(display.args, "&offline-peer");
    assert_eq!(display.status_text, "ok");
    assert_eq!(
        display.parent_call_id.as_ref().map(ToolCallId::as_str),
        Some("outer")
    );
    assert!(matches!(display.info_chips.as_slice(), [chip] if chip.starts_with("gen ")));
    h.shutdown().expect("shutdown");
}

/// Independent dispatch needs no offer and preserves public transcript
/// ownership even for nested calls, attachment-only sends and prefixed
/// backings.
#[test]
fn direct_message_bridge_dispatches_only_via_public_message() {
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
        let owner = crate::test_connection_id("bridge");
        let other = crate::test_connection_id("other");
        let _other_sink = connect_ready_configured_extension(
            &mut h,
            "other",
            "second",
            tau_proto::ClientKind::Tool,
        );
        let other_spec = bridge::direct_spec("other_send");
        assert!(!h.valid_direct_registration(&other, &other_spec));
        h.extensions
            .entries
            .get_mut(&other)
            .expect("entry")
            .peer_capabilities
            .insert(tau_proto::PeerCapability::MessageBridge);
        h.tool_routing.registry.register(&other, other_spec);
        let spec = bridge::direct_spec("bridge_send");
        assert!(h.valid_direct_registration(&owner, &spec));
        h.tool_routing.registry.register(&owner, spec);
        assert!(!h.valid_direct_registration(&owner, &bridge::direct_spec("duplicate")));
        finish_test_agent_context_wait(&mut h, &main);
        h.dispatch_prompt_for_agent(&main, PendingPrompt::user("send".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        assert!(
            !prompt
                .tools
                .iter()
                .any(|t| t.name.as_str() == "bridge_send")
        );
        assert!(!prompt.system_prompt.contains("bridge_send"));
        if mode == Codemode::Disabled {
            h.handle_provider_response_finished(provider_tool_response(&prompt,"outer","message",tau_proto::json_to_cbor(&serde_json::json!({
                "recipient_id":"!bridge/room","attachments":[{"blob":"0123456789abcdef01234567","filename":"a.txt"}],
                "attachment_mode":"upload","options":{"reply_to":"ts"}
            })))).expect("dispatch");
        } else {
            let code = if mode == Codemode::Hybrid {
                r#"
room = "!bridge/room"
assert isinstance(await tools.channel_action(destination="!second/room",operation="describe"),ToolError)
assert isinstance(await tools.message(recipient_id="!second/room", message="denied"),ToolError)
info = await tools.channel_action(destination=room, operation="describe")
a = info[0]["actions"][0]
assert a["attachments_only"] and a["modes"] == ["upload"] and "backing" not in a, info
assert "reply_to" in a["options"]["properties"]
try:
    tools.message(recipient_id=room,message="no",options={"unknown":True})
    assert False
except RuntimeError:
    pass
print(await tools.message(recipient_id=room,message="body",options={"reply_to":"ts"}), end='')
"#
            } else {
                r#"(wait ((import-tool "functions" "message") 'recipient_id "!bridge/room" 'message "body"))"#
            };
            batch(&mut h, &prompt, &[("outer", "main", code)]);
            lock_loss::pump_until(&mut h, |h| {
                event_log_contains_any_source(h, |event| {
                    matches!(event,Event::ToolStarted(s) if s.tool_name.as_str()=="bridge_send")
                        || matches!(event,Event::ProviderToolError(e) if e.call_id.as_str()=="outer")
                })
            });
        }
        let events = event_log_events(&h);
        let starts = events
            .iter()
            .filter_map(|e| match e {
                Event::ToolStarted(s) if s.tool_name.as_str() == "bridge_send" => Some(s),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            starts.len(),
            1,
            "{mode:?}: {:?}",
            events
                .iter()
                .filter(|e| matches!(e, Event::ProviderToolError(_) | Event::ToolError(_)))
                .collect::<Vec<_>>()
        );
        let start = starts[0];
        assert_eq!(
            start.model_visible_name.as_ref().expect("public").as_str(),
            "message"
        );
        assert_eq!(start.agent_id, main);
        assert_eq!(
            start.parent_call_id.as_ref().map(|id| id.as_str()),
            (mode != Codemode::Disabled).then_some("outer")
        );
        assert!(events.iter().any(|e|matches!(e,Event::ToolRequest(r) if r.call_id==start.call_id && r.tool_name.as_str()=="message" && r.arguments==start.arguments)));
        h.handle_extension_event_inner(
            &owner,
            Event::ToolResultReported(final_tool_result(
                start.call_id.as_str(),
                "bridge_send",
                "receipt",
            )),
        )
        .expect("result");
        if mode != Codemode::Disabled {
            assert_snippet_result(&mut h, "receipt");
        } else {
            assert!(event_log_contains_any_source(
                &h,
                |e| matches!(e,Event::ProviderToolResult(r) if r.tool_name.as_str()=="message" && r.call_id==start.call_id)
            ));
        }
        h.handle_extension_event_inner(
            &owner,
            Event::ToolUnregistrationDeclared(tau_proto::ToolUnregistrationDeclared {
                tool_name: ToolName::new("bridge_send"),
            }),
        )
        .expect("unregister");
        h.shutdown().expect("shutdown");
    }
}

/// A bridge can require a reply target only when the caller supplies options.
#[test]
fn direct_message_bridge_preserves_optional_options() {
    use serde_json::json;

    for (options, accepted) in [
        (None, true),
        (Some(json!({})), false),
        (Some(json!({"reply_to":"target-1"})), true),
    ] {
        let td = TempDir::new().expect("state");
        let mut h = messaging(&td);
        let main = h.main_agent_id().expect("main").clone();
        h.config.accepted_harness_settings.startup.codemode = Codemode::Disabled.into();
        let _sink = bridge::connect(&mut h);
        let owner = crate::test_connection_id("bridge");
        let mut spec = bridge::direct_spec("bridge_send");
        spec.parameters.as_mut().expect("parameters")["properties"]["options"]["required"] =
            json!(["reply_to"]);
        assert!(h.valid_direct_registration(&owner, &spec));
        h.tool_routing.registry.register(&owner, spec);
        finish_test_agent_context_wait(&mut h, &main);
        h.dispatch_prompt_for_agent(&main, PendingPrompt::user("send".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let mut args = json!({"recipient_id":"!bridge/room","message":"body"});
        if let Some(options) = options {
            args["options"] = options;
        }
        let args = tau_proto::json_to_cbor(&args);
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            "outer",
            "message",
            args.clone(),
        ))
        .expect("dispatch");

        let events = event_log_events(&h);
        let starts = events
            .iter()
            .filter_map(|event| match event {
                Event::ToolStarted(start) if start.tool_name.as_str() == "bridge_send" => {
                    Some(&start.arguments)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if accepted {
            assert_eq!(starts, [&args], "forward original arguments unchanged");
        } else {
            assert!(starts.is_empty(), "invalid options reached the bridge");
            assert!(events.iter().any(|event| {
                matches!(event, Event::ProviderToolError(error)
                    if error.call_id.as_str() == "outer"
                    && error.tool_name.as_str() == "message"
                    && error.message == "invalid bridge message arguments")
            }));
        }
        h.shutdown().expect("shutdown");
    }
}

/// Changing the hidden declaration while a start is intercepted must not
/// forward the original send to the replacement or retry via scoped routes.
#[test]
fn direct_message_bridge_rechecks_an_intercepted_start() {
    for rewrite_ordinary in [false, true] {
        let td = TempDir::new().expect("state");
        let mut h = messaging(&td);
        let main = h.main_agent_id().expect("main").clone();
        h.config.accepted_harness_settings.startup.codemode = Codemode::Disabled.into();
        let _sink = bridge::connect(&mut h);
        let owner = crate::test_connection_id("bridge");
        let mut spec = bridge::direct_spec("bridge_send");
        h.runtime_io
            .bus
            .set_protocol_version(&owner, tau_proto::ProtocolVersion::new(29, 55));
        assert!(!h.valid_direct_registration(&owner, &spec));
        h.runtime_io
            .bus
            .set_protocol_version(&owner, tau_proto::PROTOCOL_VERSION);
        h.handle_extension_event_inner(
            &owner,
            Event::ToolRegistrationDeclared(tau_proto::ToolRegistrationDeclared {
                tool: spec.clone(),
                tool_group: None,
                prompt_fragment: None,
            }),
        )
        .expect("registration");
        finish_test_agent_context_wait(&mut h, &main);
        h.dispatch_prompt_for_agent(&main, PendingPrompt::user("send".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let sink = connect_test_tool(&mut h, "start-interceptor");
        h.handle_extension_event(
            "start-interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(tau_proto::EventName::TOOL_STARTED)],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept starts");
        let recipient = if rewrite_ordinary {
            "@other"
        } else {
            "!route:bridge/room"
        };
        let args = serde_json::json!({"recipient_id":recipient,"message":"test"});
        h.handle_provider_response_finished(provider_tool_response(
            &prompt,
            "outer",
            "message",
            tau_proto::json_to_cbor(&args),
        ))
        .expect("dispatch");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        let replacement = if rewrite_ordinary {
            let (mut event, _) = intercepted_payload(&sink);
            let Event::ToolStarted(start) = &mut event else {
                panic!("ordinary start")
            };
            assert_eq!(start.tool_name.as_str(), "message");
            assert!(start.invocation_policy.response_phase.is_none());
            start.tool_name = spec.name;
            start.call_id = "unrelated".into();
            Some(Box::new(event))
        } else {
            spec.description = Some("replacement".into());
            h.tool_routing.registry.register(&owner, spec);
            None
        };
        h.handle_extension_event(
            "start-interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(replacement),
            })),
        )
        .expect("release");
        assert!(!event_log_contains_any_source(
            &h,
            |e| matches!(e,Event::ToolStarted(s) if s.call_id.as_str()=="outer" || s.tool_name.as_str()=="bridge_send")
        ));
        assert!(event_log_contains_any_source(
            &h,
            |e| matches!(e,Event::ProviderToolError(r) if r.call_id.as_str()=="outer" && r.tool_name.as_str()=="message")
        ));
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn cli_forward_delegates_once_through_exec() {
    let td = TempDir::new().expect("state");
    let mut h = messaging(&td);
    let main = h.main_agent_id().expect("main").clone();
    let role = h.config.selected_role.clone();
    let worker = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let (connection, mut reader) = cli::caller(&mut h);
    cli::deliver_with_schema(
        &mut h,
        &connection,
        main,
        true,
        Some(r#"{"type":"integer"}"#.into()),
    );
    let address = h
        .peer_messaging
        .cli_replies
        .keys()
        .next()
        .expect("address")
        .clone();
    let prompt = read_nth_prompt_created(&h, 0);
    assert_snippet(
        &mut h,
        &prompt,
        &format!(
            r#"
result = await tools.route(operation="forward", source={address:?}, target="@{worker}", purpose="Answer directly")
assert isinstance(result, str), result
print("ok", end='')
"#
        ),
        "ok",
    );
    let prompt = (1..=2)
        .map(|i| read_nth_prompt_created(&h, i))
        .find(|p| p.agent_id == worker)
        .expect("worker");
    let code =
        format!(r#"print(await tools.message(recipient_id={address:?},message="42"), end='')"#);
    batch(&mut h, &prompt, &[("answer", "main", &code)]);
    assert!(snippet_result_for(&mut h, "answer").as_text().is_some());
    assert!(matches!(
        reader.read_message().expect("ack"),
        Some(HarnessOutputMessage::CliMessageResult(
            tau_proto::CliMessageResult::Delivered { .. }
        ))
    ));
    assert_eq!(
        reader.read_message().expect("reply"),
        Some(HarnessOutputMessage::CliMessageResult(
            tau_proto::CliMessageResult::Response {
                message: "42".into()
            }
        ))
    );
    h.shutdown().expect("shutdown");
}
