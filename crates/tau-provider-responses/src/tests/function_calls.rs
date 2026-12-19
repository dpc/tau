use serde_json::json;

use super::*;

fn call(arguments: Option<&str>) -> Value {
    let mut item = json!({"type":"function_call","call_id":"c","name":"run"});
    if let Some(raw) = arguments {
        item["arguments"] = json!(raw);
    }
    item
}

fn added(item: &Value) -> Value {
    json!({"type":"response.output_item.added","output_index":0,"item":item})
}

fn done(item: &Value) -> Value {
    json!({"type":"response.output_item.done","output_index":0,"item":item})
}

fn delta(text: &str) -> Value {
    json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":text})
}

fn arguments_done(text: &str) -> Value {
    json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":text})
}

fn completed(items: &[Value]) -> Value {
    json!({"type":"response.completed","response":{"output":items}})
}

fn stream(events: &[Value], terminal: &str) -> AttemptOutcome {
    let mut lines: Vec<_> = events.iter().map(Value::to_string).collect();
    lines.push(terminal.to_owned());
    run_sse_terminal_event(&lines.join("\n\ndata: "))
}

fn assert_call(items: &[ContextItem], raw: &str) {
    let [ContextItem::ToolCall(call)] = items else {
        panic!("expected a single call: {items:?}");
    };
    assert_eq!(
        call.arguments,
        tau_proto::json_to_cbor(&serde_json::from_str(raw).expect("expected JSON"))
    );
    assert_eq!(lower_call(call)["arguments"], raw);
}

#[test]
fn successful_terminals_parse_accumulated_arguments_without_done_events() {
    for (initial, terminal) in [
        (None, r#"{"type":"response.completed"}"#),
        (Some(""), r#"{"type":"response.done"}"#),
        (Some(""), "[DONE]"),
    ] {
        let outcome = stream(
            &[
                added(&call(initial)),
                delta(" { \"count\""),
                delta(" : 1 } "),
            ],
            terminal,
        );
        let AttemptOutcome::Completed(success) = outcome else {
            panic!("expected completed call")
        };
        assert_eq!(success.stop_reason, ProviderStopReason::ToolCalls);
        assert_call(&success.output_items, " { \"count\" : 1 } ");
    }
    for raw in ["null", r#""{}""#, "[1]"] {
        let mut state = State::default();
        state
            .apply_event(&completed(&[call(Some(raw))]).to_string())
            .expect("accepted event");
        assert_call(&state.output_items(), raw);
    }
}

#[test]
fn invalid_accumulated_call_blocks_the_entire_attempt() {
    for raw in ["", "{"] {
        let mut second = added(&call(None));
        second["output_index"] = json!(1);
        second["item"]["call_id"] = json!("other");
        let mut fragment = delta(raw);
        fragment["output_index"] = json!(1);
        let mut events = vec![done(&call(Some("{}"))), second];
        if !raw.is_empty() {
            events.push(fragment);
        }
        assert!(!matches!(
            stream(&events, "[DONE]"),
            AttemptOutcome::Completed(_)
        ));
        let mut state = State::default();
        for event in events {
            state
                .apply_event(&event.to_string())
                .expect("accepted event");
        }
        assert!(matches!(
            state.apply_event(r#"{"type":"response.completed"}"#),
            Err(Error::Json)
        ));
        assert!(state.terminal.is_none());
    }
}

#[test]
fn wire_fields_require_strings_and_final_arguments_require_json() {
    let mut state = State::default();
    state
        .apply_event(&added(&call(None)).to_string())
        .expect("provisional call");
    for raw in ["", "{"] {
        let item = call(Some(raw));
        for event in [done(&item), completed(&[item]), arguments_done(raw)] {
            assert!(matches!(
                state.apply_event(&event.to_string()),
                Err(Error::Json)
            ));
        }
    }
    for field in [None, Some(Value::Null), Some(json!({}))] {
        let mut item = call(None);
        let mut arg_done = json!({"type":"response.function_call_arguments.done","output_index":0});
        let mut fragment =
            json!({"type":"response.function_call_arguments.delta","output_index":0});
        if let Some(value) = &field {
            item["arguments"] = value.clone();
            arg_done["arguments"] = value.clone();
            fragment["delta"] = value.clone();
        }
        for event in [
            done(&item),
            completed(std::slice::from_ref(&item)),
            arg_done,
            fragment,
        ] {
            assert!(matches!(
                state.apply_event(&event.to_string()),
                Err(Error::UnsupportedOutput)
            ));
        }
        if field.is_some() {
            item["status"] = json!("incomplete");
            for event in [added(&item), done(&item)] {
                assert!(matches!(
                    State::default().apply_event(&event.to_string()),
                    Err(Error::UnsupportedOutput)
                ));
            }
        }
    }
}

#[test]
fn done_seals_arguments_without_renewing_idle_for_matching_bytes() {
    let item = call(Some(" { }"));
    let mut state = State::default();
    let start = added(&item).to_string();
    state.apply_event(&start).expect("accepted event");
    assert!(
        !state
            .apply_event(&delta("").to_string())
            .expect("accepted event")
    );
    assert!(matches!(
        state.apply_event(&start),
        Err(Error::UnsupportedOutput)
    ));
    let seal = arguments_done(" { }").to_string();
    let finish = done(&item).to_string();
    for completion in [&seal, &finish] {
        assert!(!state.apply_event(completion).expect("accepted event"));
        assert!(!state.apply_event(&seal).expect("accepted event"));
        for late in [delta(" "), arguments_done("{}"), added(&item)] {
            assert!(matches!(
                state.apply_event(&late.to_string()),
                Err(Error::UnsupportedOutput)
            ));
        }
        assert_call(&state.output_items(), " { }");
    }
    assert!(matches!(
        state.apply_event(&finish),
        Err(Error::UnsupportedOutput)
    ));
    assert_eq!(state.semantic_progress_revision, 1);
}

#[test]
fn authoritative_item_can_correct_sealed_arguments() {
    let raw = " { \"count\" : 2 } ";
    let events = [
        added(&call(None)),
        arguments_done(r#"{"count":1}"#),
        done(&call(Some(raw))),
    ];
    let AttemptOutcome::Completed(success) = stream(&events, r#"{"type":"response.completed"}"#)
    else {
        panic!("expected corrected call")
    };
    assert_call(&success.output_items, raw);
}

#[test]
fn incomplete_items_survive_length_but_need_replacement_for_execution() {
    let length = r#"{"type":"response.incomplete","response":{"id":"resp","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":9,"output_tokens":4}}}"#;
    for raw in [None, Some(""), Some("{"), Some("{}")] {
        let mut item = call(raw);
        item["status"] = json!("incomplete");
        let events = [done(&item)];
        let AttemptOutcome::Completed(success) = stream(&events, length) else {
            panic!("expected length")
        };
        assert_eq!(success.stop_reason, ProviderStopReason::Length);
        assert_eq!(success.provider_response_id.as_deref(), Some("resp"));
        assert_eq!(success.usage.expect("usage").response_received_tokens, 4);
        assert!(
            matches!(success.output_items.as_slice(),[ContextItem::ToolCall(call)] if call.raw_arguments_json.as_deref() == Some(raw.unwrap_or("")))
        );
        let mut state = State::default();
        state
            .apply_event(&events[0].to_string())
            .expect("accepted event");
        for event in [
            delta(" "),
            arguments_done("{}"),
            done(&call(Some("{}"))),
            json!({"type":"response.completed"}),
            completed(&[item]),
        ] {
            assert!(matches!(
                state.apply_event(&event.to_string()),
                Err(Error::UnsupportedOutput)
            ));
            assert!(state.terminal.is_none());
        }
        state
            .apply_event(&completed(&[call(Some("42"))]).to_string())
            .expect("accepted event");
        assert_call(&state.output_items(), "42");
    }
}

#[test]
fn unknown_items_only_displace_streamed_calls_in_authoritative_arrays() {
    let unknown = json!({"type":"future"});
    let message =
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]});
    let events = [done(&call(Some("1"))), done(&unknown)];
    let AttemptOutcome::Completed(success) = stream(&events, r#"{"type":"response.completed"}"#)
    else {
        panic!("expected original call")
    };
    assert_call(&success.output_items, "1");

    let AttemptOutcome::Completed(success) =
        stream(&events, &completed(&[unknown.clone(), message]).to_string())
    else {
        panic!("expected message")
    };
    assert_eq!(success.stop_reason, ProviderStopReason::EndTurn);
    assert!(matches!(
        success.output_items.as_slice(),
        [ContextItem::Message(_)]
    ));

    let AttemptOutcome::Completed(success) = stream(
        &events,
        &completed(&[unknown.clone(), call(Some("2"))]).to_string(),
    ) else {
        panic!("expected corrected call")
    };
    assert_call(&success.output_items, "2");
    assert!(matches!(
        completed_reasoning_state().apply_event(&completed(&[unknown]).to_string()),
        Err(Error::UnsupportedOutput)
    ));
}
