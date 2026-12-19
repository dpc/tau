//! Full CLI delegation through ordinary worker receipt publication.
use serde_json::json;
use tau_proto::SessionStartReason;

use super::super::channel_route::{control, terminal_display};
use super::*;

fn agents(h: &mut Harness) -> (AgentId, AgentId) {
    configure_main_role(h, "engineer");
    let main = h.ensure_main_agent().expect("main").expect("available");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    (main, worker)
}

fn forward(address: &str, worker: &AgentId) -> serde_json::Value {
    json!({"operation":"forward","source":address,"target":format!("@{worker}"),"purpose":"Route audit only"})
}

fn finish(h: &mut Harness, agent: &AgentId) {
    let id = event_log_events(h)
        .into_iter()
        .rev()
        .find_map(|e| match e {
            Event::AgentPromptCreated(p) if &p.agent_id == agent => Some(p.agent_prompt_id),
            _ => None,
        })
        .expect("active prompt");
    h.handle_provider_response_finished(dispatch::provider_text_response(
        &id,
        agent.clone(),
        "done",
    ))
    .expect("final");
}

fn receipts(h: &Harness, worker: &AgentId) -> Vec<tau_proto::AgentMessageReceived> {
    h.session_runtime
        .agent_store
        .snapshot_agent_events_for_test(worker.as_str())
        .expect("worker history")
        .into_iter()
        .filter_map(|e| match e.event {
            Event::AgentMessageReceived(m) => Some(m),
            _ => None,
        })
        .collect()
}

#[test]
fn cli_forward_keeps_one_socket_and_moves_the_reminder() {
    let tmp = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(tmp.path()).expect("launch");
    let (main, worker) = agents(&mut h);
    let (connection, mut reader) = caller(&mut h);
    h.handle_client_message(
        &connection,
        HarnessInputMessage::CliMessage(tau_proto::CliMessageRequest {
            session_id: h.session_runtime.current_session_id.clone(),
            recipient: tau_proto::ExternalAgentMessageRecipient::Exact(main.clone()),
            wait_response: true,
            delivery_delay: Some(Duration::ZERO),
            message: format!("verbatim-{}", "x".repeat(65000)),
            response_schema: Some(r#"{"type":"object"}"#.into()),
        }),
    )
    .expect("delivery");
    let address = pending_reply_address(&h);
    assert!(matches!(
        reader.read_message().expect("ack"),
        Some(HarnessOutputMessage::CliMessageResult(
            CliMessageResult::Delivered { .. }
        ))
    ));
    h.publish_cli_response(&address, "[]".into())
        .expect_err("first correction");
    h.config
        .accepted_harness_settings
        .notification_delivery
        .agent_message =
        NotificationDeliveryPolicy::from_millis(60000, 60000, 60000).expect("delayed defaults");
    control(&mut h, &main, forward(&address, &worker));
    let original = receipts(&h, &main).pop().expect("request");
    let copies = receipts(&h, &worker);
    assert_eq!(copies.len(), 1);
    let copy = &copies[0];
    assert_ne!(copy.message_id, original.message_id);
    assert_eq!(copy.sender_id, original.sender_id);
    assert_eq!(copy.message, original.message);
    assert_eq!(copy.cli_origin, original.cli_origin);
    assert_eq!(copy.delivery_delay, Some(Duration::ZERO));
    assert!(copy.message.body().contains("JSON Schema:"));
    let prompt = read_nth_prompt_created(&h, 1);
    assert_eq!(prompt.agent_id, worker);
    let text = serde_json::to_string(&prompt.context.flatten()).expect("prompt");
    assert_eq!(text.matches("verbatim-").count(), 1);
    assert!(
        text.contains(&address)
            && text.contains("JSON Schema:")
            && !text.contains("Route audit only")
    );
    finish(&mut h, &main);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
        1
    );
    finish(&mut h, &worker);
    finish(&mut h, &worker);
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e,Event::AgentPromptSteered(p) if p.text.contains(&address))
        ),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
        2
    );
    h.publish_cli_response(&address, "[]".into())
        .expect_err("second correction");
    h.publish_cli_response(&address, "{}".into())
        .expect("valid");
    for correction in [1, 2] {
        assert_eq!(
            reader.read_message().expect("shared budget"),
            Some(HarnessOutputMessage::CliMessageResult(
                CliMessageResult::CorrectionRequested { correction }
            ))
        );
    }
    assert_eq!(
        reader.read_message().expect("final"),
        Some(HarnessOutputMessage::CliMessageResult(
            CliMessageResult::Response {
                message: "{}".into()
            }
        ))
    );
    assert!(h.publish_cli_response(&address, "{}".into()).is_err());
    h.shutdown().expect("flush");
    drop(h);
    let mut h = quiet_provider_harness_with_start_reason(tmp.path(), SessionStartReason::Resume)
        .expect("resume");
    assert_eq!(receipts(&h, &worker), copies);
    assert!(h.publish_cli_response(&address, "{}".into()).is_err());
    h.shutdown().expect("shutdown");
}

#[test]
fn cli_forward_busy_worker_arms_only_after_consumption() {
    let tmp = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(tmp.path()).expect("launch");
    let (main, worker) = agents(&mut h);
    h.dispatch_prompt_for_agent(&worker, PendingPrompt::user("old work".into()))
        .expect("dispatch");
    let (connection, _reader) = caller(&mut h);
    deliver(&mut h, &connection, main.clone(), true);
    let address = pending_reply_address(&h);
    let args = forward(&address, &worker);
    let sink = intercept_cli_receive(&mut h);
    control(&mut h, &main, args.clone());
    assert!(matches!(
        intercepted_payload(&sink).0,
        Event::AgentMessageReceived(_)
    ));
    control(&mut h, &main, args.clone());
    pass_cli_receive(&mut h);
    pass_cli_receive(&mut h);
    control(&mut h, &main, args);
    assert_eq!(receipts(&h, &worker).len(), 1);
    assert!(h.pending_cli_replies(&main).is_empty());
    assert!(h.pending_cli_replies(&worker).is_empty());
    finish(&mut h, &worker);
    h.try_advance_queue();
    assert_eq!(h.pending_cli_replies(&worker), vec![address]);
    h.shutdown().expect("shutdown");
}

#[test]
fn cli_forward_late_receipt_rechecks_ownership() {
    for race in ["disconnect", "reply", "stale", "drop", "disabled"] {
        let tmp = TempDir::new().expect("dir");
        let mut h = quiet_provider_harness(tmp.path()).expect("launch");
        let (main, worker) = agents(&mut h);
        let (connection, _reader) = caller(&mut h);
        deliver(&mut h, &connection, main.clone(), true);
        let address = pending_reply_address(&h);
        let args = forward(&address, &worker);
        control(&mut h, &worker, args.clone());
        control(&mut h, &main, forward(&address, &main));
        for (field, value) in [
            ("operation", "assign"),
            ("current", "1"),
            ("generation", "1"),
            ("target", "&elsewhere"),
        ] {
            let mut invalid = args.clone();
            invalid[field] = json!(value);
            control(&mut h, &main, invalid);
        }
        assert!(receipts(&h, &worker).is_empty());
        let sink = intercept_cli_receive(&mut h);
        let call = control(&mut h, &main, args);
        assert!(matches!(
            intercepted_payload(&sink).0,
            Event::AgentMessageReceived(_)
        ));
        assert_eq!(h.pending_cli_replies(&main), vec![address.clone()]);
        match race {
            "disconnect" => h.handle_disconnect(&connection),
            "reply" => h
                .publish_cli_response(&address, "done".into())
                .expect("reply"),
            "disabled" => h
                .config
                .available_roles
                .get_mut("engineer")
                .expect("role")
                .disable_tools
                .push(ToolName::new("message")),
            "stale" => {
                h.agent_runtime
                    .agent_registry
                    .agents
                    .get_mut(&worker)
                    .expect("worker")
                    .dispatch
                    .terminating = true
            }
            _ => {}
        }
        if race == "drop" {
            h.handle_extension_event(
                "cli-receive-interceptor",
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Drop,
                })),
            )
            .expect("drop");
        } else {
            pass_cli_receive(&mut h);
        }
        assert!(receipts(&h, &worker).is_empty(), "{race}");
        assert_eq!(
            event_log_count(&h, |e| matches!(e,Event::ToolError(t) if t.call_id==call)),
            1,
            "{race}"
        );
        if matches!(race, "drop" | "stale" | "disabled") {
            assert_eq!(h.pending_cli_replies(&main), vec![address]);
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn cli_forward_interrupts_input_wait() {
    let tmp = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(tmp.path()).expect("launch");
    let (main, worker) = agents(&mut h);
    h.dispatch_prompt_for_agent(&worker, PendingPrompt::user("await forwarded input".into()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(dispatch::provider_tool_response(
        &prompt,
        "waiting",
        "wait",
        tau_proto::json_to_cbor(&json!({"timeout_minutes":10})),
    ))
    .expect("wait");
    assert!(h.input_wait_pending_for(&worker));
    let (connection, _reader) = caller(&mut h);
    deliver(&mut h, &connection, main.clone(), true);
    let address = pending_reply_address(&h);
    h.config
        .accepted_harness_settings
        .notification_delivery
        .agent_message =
        NotificationDeliveryPolicy::from_millis(60000, 60000, 60000).expect("delayed defaults");
    control(&mut h, &main, forward(&address, &worker));
    assert!(!h.input_wait_pending_for(&worker));
    let prompt = read_nth_prompt_created(&h, 2);
    assert_eq!(prompt.agent_id, worker);
    assert_eq!(h.pending_cli_replies(&worker), vec![address]);
    h.shutdown().expect("shutdown");
}

#[test]
fn cli_forward_requires_consumption_and_preserves_native_sources() {
    let tmp = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(tmp.path()).expect("launch");
    let (main, worker) = agents(&mut h);
    h.dispatch_prompt_for_agent(&main, PendingPrompt::user("old task".into()))
        .expect("dispatch");
    let (connection, _reader) = caller(&mut h);
    deliver(&mut h, &connection, main.clone(), true);
    let address = pending_reply_address(&h);
    let call = control(&mut h, &main, forward(&address, &worker));
    let display = terminal_display(&h, &call);
    assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
    assert_eq!(display.args, "CLI reply");
    let call = control(&mut h, &main, forward("!cli-bridge/room", &worker));
    let display = terminal_display(&h, &call);
    assert_eq!(display.args, "!cli-bridge/room");
    assert!(display.status_text.contains("not advertised"));
    assert!(receipts(&h, &worker).is_empty());
    h.shutdown().expect("shutdown");
}

/// A challenged final leaves main in the consuming turn with a live address.
/// The worker gets the request, but that address has spent its one reminder.
#[test]
fn cli_forward_after_challenge_preserves_spent_reminder() {
    let tmp = TempDir::new().expect("dir");
    let mut h = quiet_provider_harness(tmp.path()).expect("launch");
    let (main, worker) = agents(&mut h);
    let (connection, _reader) = caller(&mut h);
    deliver(&mut h, &connection, main.clone(), true);
    let address = pending_reply_address(&h);
    finish(&mut h, &main);
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e,Event::AgentPromptSteered(p) if p.text.contains(&address))
        ),
        1
    );
    control(&mut h, &main, forward(&address, &worker));
    assert_eq!(receipts(&h, &worker).len(), 1);
    finish(&mut h, &main);
    finish(&mut h, &worker);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::AgentOuterTurnFinished(_))),
        2
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e,Event::AgentPromptSteered(p) if p.text.contains(&address))
        ),
        1
    );
    h.publish_cli_response(&address, "final".into())
        .expect("still live");
    h.shutdown().expect("shutdown");
}
