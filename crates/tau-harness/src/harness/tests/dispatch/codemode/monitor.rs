//! Real Python feeds through declaration, streaming and terminal handling.

use super::*;

fn request(prompt: &AgentPromptCreated, id: &str, code: &str) -> ProviderResponseFinished {
    provider_tool_response(
        prompt,
        id,
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({
            "monitor":true, "vm_id":"watch", "wait_seconds":120, "code":code
        })),
    )
}

#[test]
fn saved_future_filters_updates_and_wakes_a_reaction_before_its_terminal() {
    let td = TempDir::new().expect("directory");
    let (mut h, launch) = setup(td.path(), true);
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    batch(
        &mut h,
        &launch,
        &[(
            "start",
            "watch",
            "f = tools.streamed()\nprint('saved', end='')",
        )],
    );
    assert_eq!(snippet_result_for(&mut h, "start").as_text(), Some("saved"));
    let [nested]: [_; 1] = nested_calls(&h, "start", "streamed")
        .try_into()
        .expect("one start");
    let prompt = read_nth_prompt_created(&h, 1);
    let watch = request(
        &prompt,
        "watcher",
        r#"
async for event in updates(f):
    text = event["update"]["text"]
    if text.startswith("alert"):
        notify(text)
print(await f)
"#,
    );
    h.handle_provider_response_finished(watch)
        .expect("start watcher");
    callback(&mut h);
    let owner = crate::test_connection_id("nested-owner");
    let emit = |h: &mut Harness, sequence, text: &str| {
        h.handle_extension_event_inner(
            &owner,
            Event::ToolOutputReported(tau_proto::ToolOutputReport {
                call_id: nested.clone(),
                tool_name: ToolName::new("streamed"),
                sequence,
                text: text.into(),
                omitted_bytes: 0,
            }),
        )
        .expect("nested update");
        callback(h);
    };
    emit(&mut h, 0, "private-noise");
    assert!(h.next_notification_delivery_deadline().is_none());
    emit(&mut h, 1, "alert-one");
    callback(&mut h);
    let due = h
        .next_notification_delivery_deadline()
        .expect("partial wake");
    h.process_runtime_deadlines_at(due);
    let reaction = read_nth_prompt_created(&h, 2);
    assert!(h.is_running_tool_call(&"watcher".into()));
    let source = materialized_source_text(
        h.session_runtime
            .agent_store
            .agent(agent.as_str())
            .expect("tree"),
    );
    assert_eq!(source.matches("alert-one").count(), 1);
    assert!(!source.contains("private-noise"));
    assert_snippet(&mut h, &reaction, "print('reacted', end='')", "reacted");
    emit(&mut h, 2, "alert-two");
    callback(&mut h);
    let mut terminal = final_tool_result(nested.as_str(), "streamed", "");
    terminal.result = tau_proto::ToolOutput::new()
        .body("aggregate")
        .stream_tail("tail")
        .into_cbor()
        .expect("result");
    h.handle_extension_event_inner(&owner, Event::ToolResultReported(terminal))
        .expect("terminal");
    callback(&mut h);
    drive(&mut h, 1);
    let events = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let mut updates = Vec::new();
    let mut finished = false;
    for record in &events {
        match &record.event {
            Event::ToolOutputUpdated(u) => {
                assert!(!finished);
                assert_eq!(u.output.call_id, "watcher");
                updates.push((u.output.sequence, u.output.text.as_str()));
            }
            Event::ToolBackgroundResult(r) if r.call_id.as_str() == "watcher" => {
                assert!(
                    r.captured_output
                        .as_ref()
                        .expect("capture")
                        .text
                        .contains("aggregate")
                );
                finished = true;
            }
            _ => {}
        }
    }
    assert!(finished);
    assert_eq!(updates, [(0, "alert-one"), (1, "alert-two")]);
    tau_core::AgentTree::try_from_events(agent, &events).expect("cold replay");
    h.shutdown().expect("shutdown");
}

#[test]
fn raw_monitor_folds_bounded_notifications_before_errors_and_preserves_ordinary_feeds() {
    let td = TempDir::new().expect("directory");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    enable_worker(&mut h, Codemode::ExecOnly);
    h.provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model")
        .supported_tool_types
        .push(tau_proto::ToolType::Custom);
    let prompt = start_exec_prompt(&mut h, true);
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let code = r#"# tau: {"vm_id":"monitor","monitor":true}
for bad in [" ", "π"*4097]:
    try:
        notify(bad)
    except ValueError:
        pass
    else:
        assert False
for i in range(8):
    notify(str(i)+"π"*4095+"!")
notify("overflow")"#;
    let mut response =
        provider_tool_response(&prompt, "full", "exec", CborValue::Text(code.into()));
    let ContextItem::ToolCall(call) = &mut response.output_items[0] else {
        unreachable!()
    };
    call.tool_type = tau_proto::ToolType::Custom;
    h.handle_provider_response_finished(response)
        .expect("dispatch");
    drive(&mut h, 1);
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderToolError(r)
        if r.call_id.as_str() == "full" && r.message.contains("monitor output limit"))
    ));
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records");
    let cold = tau_core::AgentTree::try_from_events(agent, &records).expect("cold replay");
    let source = materialized_source_text(&cold);
    assert_eq!(source.matches('π').count(), 4095 * 8);
    assert!(
        source.find("7π").expect("last frame")
            < source.find("monitor output limit").expect("error")
    );
    let next = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &next,
        &[(
            "ordinary",
            "monitor",
            r#"
try:
    notify("wrong feed")
except RuntimeError:
    pass
else:
    assert False
print("x"*12000, end='')"#,
        )],
    );
    assert_eq!(
        snippet_result_for(&mut h, "ordinary")
            .as_text()
            .expect("text")
            .len(),
        12000
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn schema_repairs_cannot_promote_a_normal_call_to_a_monitor() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = setup(td.path(), true);
    let code = "tools.structured()";
    let mut malformed = provider_tool_response(
        &prompt,
        "malformed",
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({"code":code,"monitor":"true"})),
    );
    malformed.streamed_tool_items = vec![0];
    let encoded = provider_tool_response(
        &prompt,
        "encoded",
        "exec",
        CborValue::Text(serde_json::json!({"code":code,"monitor":true}).to_string()),
    );
    let repaired = provider_tool_response(
        &prompt,
        "repaired",
        "exec",
        tau_proto::json_to_cbor(
            &serde_json::json!({"code":"notify('admitted')","vm_id":null,"wait_seconds":"120","monitor":true}),
        ),
    );
    malformed.output_items.extend(encoded.output_items);
    malformed.output_items.extend(repaired.output_items);
    h.handle_provider_response_finished(malformed)
        .expect("dispatch");
    drive(&mut h, 1);
    for id in ["malformed", "encoded"] {
        assert!(nested_calls(&h, id, "structured").is_empty());
        assert!(event_log_contains_any_source(
            &h,
            |e| matches!(e, Event::ProviderToolError(r) if r.call_id.as_str() == id)
        ));
    }
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ProviderResponseFinished(r)
        if r.agent_prompt_id == prompt.agent_prompt_id && r.streamed_tool_items == [2])
    ));
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ToolOutputUpdated(r)
        if r.output.call_id.as_str() == "repaired" && r.output.text == "admitted")
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn adjacent_feeds_on_one_vm_do_not_share_monitor_policy() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = setup(td.path(), true);
    let mut response = request(
        &prompt,
        "first",
        "notify('before failure')\nprint('child id=123')\nfinish('not an answer')",
    );
    let ordinary = provider_tool_response(
        &prompt,
        "ordinary",
        "exec",
        tau_proto::json_to_cbor(&serde_json::json!({
            "code": "notify('wrong feed')", "vm_id": "watch"
        })),
    );
    response.output_items.extend(ordinary.output_items);
    response
        .output_items
        .extend(request(&prompt, "silent", "print_user('not a message')").output_items);
    response
        .output_items
        .extend(request(&prompt, "media", "image('0123456789abcdef01234567')").output_items);
    h.handle_provider_response_finished(response)
        .expect("dispatch");
    drive(&mut h, 4);
    let events = event_log_events(&h);
    for (id, reason) in [
        ("first", "text-only"),
        ("ordinary", "monitor=true"),
        ("silent", "text-only"),
        ("media", "text-only"),
    ] {
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::ProviderToolError(r)
                if r.call_id.as_str() == id && r.message.contains(reason))),
            "{id}"
        );
    }
    assert!(!events.iter().any(|e| matches!(e, Event::AgentExecFinal(_))));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ProviderToolError(r)
        if r.call_id.as_str() == "first" && r.captured_output.as_ref().is_some_and(|o|
            o.text.contains("child id=123") && !o.text.contains("not an answer"))))
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::ToolOutputUpdated(_)))
            .count(),
        1
    );
    assert!(h.tool_routing.tool_runtime.output.lanes.is_empty());
    h.shutdown().expect("shutdown");
}

#[test]
fn cancelled_monitor_cannot_emit_from_cleanup_or_lose_the_child() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = setup(td.path(), true);
    let watch = request(
        &prompt,
        "cancel",
        r#"
pending=tools.structured()
notify("before")
try:
    await pending
finally:
    notify("after")
"#,
    );
    h.handle_provider_response_finished(watch)
        .expect("dispatch");
    for _ in 0..3 {
        callback(&mut h);
    }
    let [child]: [_; 1] = nested_calls(&h, "cancel", "structured")
        .try_into()
        .expect("single call");
    let cid = ensure_test_user_agent(&mut h);
    h.publish_tool_cancel_request_for(&cid, None, "cancel".into())
        .expect("cancel");
    h.process_tool_cancellation_deadlines(Instant::now());
    drive(&mut h, 1);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::ToolOutputUpdated(_))),
        1
    );
    assert!(event_log_contains_any_source(
        &h,
        |e| matches!(e, Event::ToolCancelled(r) if r.call_id.as_str() == "cancel")
    ));
    h.handle_extension_event_inner(
        &crate::test_connection_id("nested-owner"),
        Event::ToolResultReported(final_tool_result(child.as_str(), "structured", "survived")),
    )
    .expect("child completes");
    let next = read_nth_prompt_created(&h, 1);
    batch(
        &mut h,
        &next,
        &[("recover", "watch", "print(await pending, end='')")],
    );
    assert_eq!(
        snippet_result_for(&mut h, "recover").as_text(),
        Some("survived")
    );
    h.shutdown().expect("shutdown");
}

#[test]
fn monitor_count_limit_and_silent_terminal_have_separate_budgets() {
    let td = TempDir::new().expect("directory");
    let (mut h, prompt) = setup(td.path(), true);
    let mut response = request(
        &prompt,
        "limited",
        r#"
for i in range(64):
    notify(str(i))
try:
    notify("excess")
except RuntimeError:
    pass
else:
    assert False
print("final", end='')
"#,
    );
    response
        .output_items
        .extend(request(&prompt, "quiet", "print('x'*12000, end='')").output_items);
    h.handle_provider_response_finished(response)
        .expect("dispatch");
    drive(&mut h, 2);
    assert_eq!(
        event_log_count(&h, |e| matches!(e, Event::ToolOutputUpdated(r)
        if r.output.call_id.as_str() == "limited")),
        64
    );
    for (id, clipped) in [("limited", false), ("quiet", true)] {
        assert!(event_log_contains_any_source(
            &h,
            |e| matches!(e, Event::ProviderToolResult(r)
            if r.call_id.as_str() == id && r.captured_output.as_ref().is_some_and(|o|
                o.text.len() <= 8192 && (o.omitted_bytes != 0) == clipped))
        ));
    }
    assert!(h.tool_routing.tool_runtime.output.lanes.is_empty());
    h.shutdown().expect("shutdown");
}
