use super::*;

/// Separate reasoning items must retain their own streamed indices and terminal
/// display companions, even with commentary between them and later paragraphs.
/// Snapshot materialization must match consuming output without changing opaque
/// provider bytes.
#[test]
fn reasoning_summaries_preserve_item_local_deltas_and_terminal_order() {
    let mut state = StreamState::new();
    let mut emitter = path_crate_common::StreamDeltaEmitter::default();
    let mut deltas = Vec::new();
    let first_raw = r#"{ "type":"reasoning", "id":"first", "encrypted_content":"OPAQUE-A" }"#;
    let second_raw = r#"{ "encrypted_content":"OPAQUE-B", "id":"second", "type":"reasoning" }"#;
    let events = [
        r#"{"type":"response.reasoning_summary_part.added","output_index":0}"#.to_owned(),
        r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"A"}"#.to_owned(),
        format!(r#"{{"type":"response.output_item.done","output_index":0,"item":{first_raw}}}"#),
        r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"message","role":"assistant","phase":"commentary"}}"#.to_owned(),
        r#"{"type":"response.output_text.delta","output_index":1,"delta":"checking"}"#.to_owned(),
        r#"{"type":"response.reasoning_summary_part.added","output_index":2}"#.to_owned(),
        r#"{"type":"response.reasoning_summary_text.delta","output_index":2,"delta":"B"}"#.to_owned(),
        r#"{"type":"response.reasoning_summary_text.delta","output_index":2,"delta":"β"}"#.to_owned(),
        r#"{"type":"response.reasoning_summary_part.added","output_index":0}"#.to_owned(),
        r#"{"type":"response.reasoning_summary_part.added","output_index":0}"#.to_owned(),
        r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"next"}"#.to_owned(),
        format!(r#"{{"type":"response.output_item.done","output_index":2,"item":{second_raw}}}"#),
        r#"{"type":"response.completed","response":{"id":"done"}}"#.to_owned(),
    ];
    for raw in events {
        apply_raw_json_event(&mut state, &raw, &mut |state| {
            deltas.extend(emitter.deltas(state));
        })
        .expect("accepted event");
    }
    assert_eq!(
        deltas,
        vec![
            summary_delta(0, "A"),
            tau_proto::ProviderResponseTextDelta::Message {
                output_index: 1,
                text: "checking".to_owned(),
                phase: Some(tau_proto::MessagePhase::Commentary),
            },
            summary_delta(2, "B"),
            summary_delta(2, "β"),
            summary_delta(0, "\n\nnext"),
        ]
    );
    assert!(emitter.deltas(&state).is_empty());
    let snapshot = state.output_items_snapshot();
    assert_eq!(snapshot, state.into_output_items());
    assert_eq!(snapshot.len(), 5);
    assert_eq!(snapshot[0], summary_item("A\n\nnext"));
    assert_eq!(snapshot[3], summary_item("Bβ"));
    for (index, raw) in [(1, first_raw), (4, second_raw)] {
        let ContextItem::Reasoning(item) = &snapshot[index] else {
            panic!("expected opaque reasoning");
        };
        assert_eq!(item.raw_json(), raw);
    }
    let ContextItem::Message(message) = &snapshot[2] else {
        panic!("expected commentary");
    };
    assert_eq!(message.phase, Some(tau_proto::MessagePhase::Commentary));
    assert_eq!(
        message.content,
        vec![ContentPart::Text {
            text: "checking".to_owned()
        }]
    );
}

/// Empty first parts cannot steal another item's index or create display items.
/// Summaries without opaque companions still materialize in provider index
/// order, not arrival order, and progress counts only actual UTF-8 summary
/// bytes.
#[test]
fn reasoning_summaries_ignore_empty_parts_and_order_summary_only_items() {
    let mut state = StreamState::new();
    let mut emitter = path_crate_common::StreamDeltaEmitter::default();
    for raw in [
        r#"{"type":"response.reasoning_summary_part.added","output_index":0}"#,
        r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":""}"#,
    ] {
        apply_raw_json_event(&mut state, raw, &mut |_| {}).expect("empty part");
    }
    assert!(!state.has_semantic_progress());
    assert!(!state.has_timed_semantic_output());
    assert!(state.output_items_snapshot().is_empty());
    assert!(emitter.deltas(&state).is_empty());
    for (index, text) in [(3, "later"), (1, "β")] {
        apply_event(
            &mut state,
            &serde_json::json!({
                "type":"response.reasoning_summary_text.delta",
                "output_index":index,
                "delta":text,
            }),
            &mut |_| {},
        )
        .expect("summary");
        assert_eq!(emitter.deltas(&state), vec![summary_delta(index, text)]);
    }
    assert!(state.has_semantic_progress());
    assert!(state.has_timed_semantic_output());
    assert_eq!(state.response_bytes_received(), 7);
    let snapshot = state.output_items_snapshot();
    assert_eq!(snapshot, vec![summary_item("β"), summary_item("later")]);
    assert_eq!(snapshot, state.into_output_items());
}

/// Build the exact public append delta expected for one reasoning item.
fn summary_delta(index: u32, text: &str) -> tau_proto::ProviderResponseTextDelta {
    tau_proto::ProviderResponseTextDelta::ReasoningText {
        output_index: index,
        kind: tau_proto::ReasoningTextKind::Summary,
        text: text.to_owned(),
    }
}

/// Build a terminal display companion without any opaque replay authority.
fn summary_item(text: &str) -> ContextItem {
    ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
        kind: tau_proto::ReasoningTextKind::Summary,
        text: text.to_owned(),
    })
}
