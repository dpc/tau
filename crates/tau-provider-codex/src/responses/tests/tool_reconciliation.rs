use serde_json::{Value, json};

use super::*;

fn accept(state: &mut StreamState, event: Value) {
    apply_event(state, &event, &mut |_| {}).expect("valid fragment");
}

fn reject(state: &mut StreamState, event: Value) {
    let before = state.logical_retained_bytes();
    assert!(
        matches!(
            apply_event(state, &event, &mut |_| panic!("published rejected event")),
            Err(LlmError::InvalidResponse(_))
        ),
        "{event}"
    );
    assert_eq!(state.logical_retained_bytes(), before);
}

fn finish(mut state: StreamState) -> ToolCallItem {
    accept(
        &mut state,
        json!({"type":"response.completed","response":{"id":"ok"}}),
    );
    let snapshot = state.output_items_snapshot();
    let mut items = state.into_output_items();
    assert_eq!(items, snapshot);
    assert_eq!(items.len(), 1);
    let ContextItem::ToolCall(call) = items.remove(0) else {
        panic!("expected call")
    };
    call
}

#[test]
fn final_snapshot_replaces_tentative_input_for_dispatch_and_replay() {
    let mut state = StreamState::new();
    accept(
        &mut state,
        json!({"type":"response.function_call_arguments.delta","item_id":"fragment","delta":r#"{"path":"a"}"#}),
    );
    let raw = r#" { "z": 1, "path":"b" } "#;
    let item = json!({"type":"response.output_item.done","item":{"type":"function_call","arguments":raw,"call_id":"call","name":"tool"}});
    accept(&mut state, item.clone());
    apply_event(&mut state, &item, &mut |_| {
        panic!("duplicate item notification")
    })
    .expect("identical snapshot");
    reject(
        &mut state,
        json!({"type":"response.function_call_arguments.delta","delta":" "}),
    );
    reject(
        &mut state,
        json!({"type":"response.output_item.added","item":{"type":"function_call"}}),
    );
    reject(
        &mut state,
        json!({"type":"response.function_call_arguments.done","arguments":"{}"}),
    );
    let call = finish(state);
    assert_eq!(cbor_to_json(&call.arguments), json!({"path":"b","z":1}));
    assert_eq!(call.raw_arguments_json.as_deref(), Some(raw));
    let replay = convert_function_call_item(&call);
    assert_eq!(replay["arguments"], raw);
    assert_eq!(replay["id"], "fc_call");

    for input in ["", "some raw text"] {
        let mut state = StreamState::new();
        accept(
            &mut state,
            json!({"type":"response.custom_tool_call_input.delta","delta":"draft"}),
        );
        accept(
            &mut state,
            json!({"type":"response.output_item.done","item":{"type":"custom_tool_call","input":input,"name":"tool","call_id":"call"}}),
        );
        let call = finish(state);
        assert_eq!(cbor_to_json(&call.arguments), input);
        assert_eq!(convert_custom_tool_call_item(&call)["input"], input);
    }
}

#[test]
fn repeated_item_with_empty_identity_does_not_reopen_the_slot() {
    for (id, name) in [("", "run"), ("call", "")] {
        let mut state = StreamState::new();
        let item = json!({"type":"response.output_item.done","item":{
            "type":"function_call","arguments":"{}","call_id":id,"name":name
        }});
        accept(&mut state, item.clone());
        apply_event(&mut state, &item, &mut |_| panic!("duplicate notification"))
            .expect("identical item");
        reject(
            &mut state,
            json!({"type":"response.output_item.done","item":{
                "type":"function_call","arguments":"{}","call_id":"call","name":"run"
            }}),
        );
    }
}

#[test]
fn finalized_empty_input_survives_late_identity_and_rejects_contradictions() {
    let mut state = StreamState::new();
    accept(
        &mut state,
        json!({"type":"response.custom_tool_call_input.delta","item_id":"item","delta":"partial"}),
    );
    let done = json!({"type":"response.custom_tool_call_input.done","input":""});
    accept(&mut state, done.clone());
    apply_event(&mut state, &done, &mut |_| {
        panic!("duplicate input notification")
    })
    .expect("identical snapshot");
    reject(
        &mut state,
        json!({"type":"response.output_item.added","item":{"type":"custom_tool_call","id":"other"}}),
    );
    accept(
        &mut state,
        json!({"type":"response.output_item.added","item":{"type":"custom_tool_call","name":"run","call_id":"call","id":"item","input":"seed"}}),
    );
    for event in [
        json!({"type":"response.custom_tool_call_input.delta","delta":"late"}),
        json!({"type":"response.custom_tool_call_input.done","input":"conflict"}),
        json!({"type":"response.function_call_arguments.done","arguments":""}),
        json!({"type":"response.output_item.done","item":{"type":"function_call"}}),
        json!({"type":"response.output_item.done","item":{"type":"custom_tool_call","input":"conflict"}}),
        json!({"type":"response.output_item.done","item":{"type":"custom_tool_call","name":"other"}}),
        json!({"type":"response.output_item.done","item":{"type":"custom_tool_call","call_id":"other"}}),
    ] {
        reject(&mut state, event);
    }
    accept(
        &mut state,
        json!({"type":"response.output_item.done","item":{"type":"custom_tool_call","id":"item","status":"completed"}}),
    );
    let call = finish(state);
    assert_eq!(call.name.as_str(), "run");
    assert_eq!(call.call_id.as_str(), "call");
    assert_eq!(
        convert_custom_tool_call_item(&call),
        json!({"type":"custom_tool_call","input":"","name":"run","call_id":"call","id":"item","status":"completed"})
    );
}

#[test]
fn structural_errors_do_not_seed_a_tool_slot() {
    let mut state = StreamState::new();
    for event in [
        json!({"type":"response.function_call_arguments.delta","delta":null}),
        json!({"type":"response.custom_tool_call_input.done"}),
        json!({"type":"response.function_call_arguments.done","arguments":{}}),
        json!({"type":"response.custom_tool_call_input.delta","delta":"x","item_id":1}),
        json!({"type":"response.output_item.done","item":{"type":"function_call","arguments":null}}),
        json!({"type":"response.output_item.done","item":{"type":"custom_tool_call","input":false}}),
        json!({"type":"response.output_item.done","item":{"type":"function_call","id":null}}),
        json!({"type":"response.output_item.done","item_id":"one","item":{"type":"function_call","id":"two"}}),
    ] {
        reject(&mut state, event);
    }
    assert!(state.output_items.is_empty());
}

#[test]
fn both_terminals_validate_before_accepting_response_identity() {
    for terminal in ["response.completed", "response.done"] {
        for raw in ["bad", "{", "", "null"] {
            for fragment in [
                json!({"type":"response.function_call_arguments.delta","delta":raw}),
                json!({"type":"response.function_call_arguments.done","arguments":raw}),
                json!({"type":"response.output_item.done","item":{"type":"function_call","arguments":raw}}),
            ] {
                let mut state = StreamState::new();
                accept(
                    &mut state,
                    json!({"type":"response.output_item.added","item":{"type":"function_call","name":"tool","call_id":"call","status":"completed"}}),
                );
                accept(&mut state, fragment);
                let result = apply_event(
                    &mut state,
                    &json!({"type":terminal,"response":{"id":"anchor","usage":{
                        "input_tokens":7,"output_tokens":3
                    }}}),
                    &mut |_| {},
                );
                if raw == "null" {
                    assert!(result.expect("valid null"));
                    let ContextItem::ToolCall(call) = &state.output_items_snapshot()[0] else {
                        panic!()
                    };
                    assert_eq!(call.arguments, tau_proto::CborValue::Null);
                } else {
                    let err = result.expect_err("malformed function arguments");
                    assert!(matches!(err.root_error(), LlmError::Json(_)));
                    assert!(err.retry_decision().is_some());
                    let accounting = err.response_accounting().expect("attempt accounting");
                    assert_eq!(accounting.provider_response_id.as_deref(), Some("anchor"));
                    let usage = accounting.usage.as_ref().expect("usage");
                    assert_eq!(usage.prompt_sent_tokens, 7);
                    assert_eq!(usage.response_received_tokens, 3);
                    assert!(state.response_id.is_none());
                    assert!(state.provider_terminal_event.is_none());
                    assert!(state.output_items_snapshot().is_empty());
                }
            }
        }
    }
}

#[test]
fn replay_sidecar_cannot_supply_even_absent_structured_fields() {
    for (kind, key, prefix) in [
        ("function_call", "arguments", "fc_"),
        ("custom_tool_call", "input", "ctc_"),
    ] {
        let mut state = StreamState::new();
        accept(
            &mut state,
            json!({"type":"response.output_item.done","item":{"type":kind,"name":"tool","call_id":"call",key:"{}"}}),
        );
        let mut call = finish(state);
        let expected = json!({"type":kind,"name":"tool","call_id":"call","id":format!("{prefix}call"),key:"{}"});
        for extra in [
            json!(["invalid"]),
            json!({"type":"bad","id":"bad","name":"bad","call_id":"bad","status":"bad","input":"bad","arguments":"bad","future":1}),
        ] {
            call.responses_envelope = Some(ResponsesToolCallEnvelope {
                extra_fields: Some(json_to_cbor(&extra)),
                ..Default::default()
            });
            let actual = if kind == "function_call" {
                convert_function_call_item(&call)
            } else {
                convert_custom_tool_call_item(&call)
            };
            let mut wanted = expected.clone();
            if extra.is_object() {
                wanted["future"] = json!(1);
            }
            assert_eq!(actual, wanted);
        }
    }
}
