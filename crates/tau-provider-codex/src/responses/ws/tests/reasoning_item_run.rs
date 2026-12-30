use serde_json::{Value, json};

use super::*;
use crate::responses::pool::{RecoveryDecision, recovery_decision};
use crate::responses::ws::reasoning_item_run::MAX_REASONING_ITEM_RUN;

const TERMINAL: &str = r#"{"type":"response.completed","response":{"id":"finished"}}"#;

fn completion(index: usize, item: &Value) -> String {
    json!({"type":"response.output_item.done","output_index":index,"item":item}).to_string()
}

fn append_reasoning(frames: &mut Vec<String>, start: usize, count: usize) {
    for index in start..start + count {
        let id = format!("rs_{index}");
        frames.push(
            json!({
                "type": "response.output_item.added",
                "output_index": index,
                "item": {"type": "reasoning", "id": id}
            })
            .to_string(),
        );
        let mut item = json!({"type":"reasoning","id":id,"summary":[]});
        if index % 2 == 0 {
            item["encrypted_content"] = "opaque fixture".into();
        }
        frames.push(completion(index, &item));
    }
}

fn queue_frames(inbound: &InboundSender, frames: &[String]) {
    for text in frames {
        inbound
            .send_blocking(InboundEvent::Event {
                text: text.clone().into(),
                read: None,
            })
            .expect("queue scripted response event");
    }
}

#[test]
fn reasoning_item_run_stops_before_late_terminal_without_retry() {
    let assistant = completion(
        0,
        &json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "answer"}],
        }),
    );
    let tool = completion(
        1,
        &json!({
            "type": "function_call", "name": "status", "call_id": "c1", "arguments": "{}"
        }),
    );
    let mut frames = vec![assistant.clone(), tool.clone()];
    append_reasoning(&mut frames, 2, MAX_REASONING_ITEM_RUN);
    // The parser accepts repeated completions, but they don't reset the run.
    frames.extend([assistant, tool]);
    frames.push(completion(
        MAX_REASONING_ITEM_RUN + 2,
        &json!({"type":"future_item"}),
    ));
    frames.push(completion(
        MAX_REASONING_ITEM_RUN + 3,
        &json!({
            "type": "message", "role": "assistant", "phase":"final_answer","content": [{"type":"output_text","text":""}]
        }),
    ));
    // The excess item has no encrypted content, but still counts.
    append_reasoning(&mut frames, MAX_REASONING_ITEM_RUN + 5, 1);
    frames.push(TERMINAL.to_owned());
    let (mut conn, inbound, mut outbound) = test_ws_conn_with_inbound_capacity(frames.len());
    queue_frames(&inbound, &frames);
    let result = conn.run_turn(
        &test_responses_config(),
        "ap-reasoning-limit",
        &PromptFixture::new().payload(),
        None,
        &mut NeverAbort,
        &mut |_| {},
        &mut |_| {},
    );
    let Err(error) = result else {
        panic!("reasoning excess must not produce an output or replay anchor");
    };
    assert!(matches!(error, LlmError::ReasoningItemRunLimit));
    assert_eq!(conn.inbound_rx.len(), 1, "late terminal remains unread");
    let deadline = Instant::now() + Duration::from_secs(1);
    while !(conn.reader_abort.is_finished() && conn.writer_abort.is_finished()) {
        assert!(Instant::now() < deadline, "both socket tasks must retire");
        std::thread::yield_now();
    }
    assert!(outbound.try_recv().is_ok());
    assert!(outbound.try_recv().is_err());
    assert_eq!(recovery_decision(&error, false), RecoveryDecision::Surface,);
    let error = crate::CodexError(error);
    assert!(error.retry_decision().is_none());
    assert!(error.failure_kind().is_none());
    assert!(error.repetition().is_none());
    assert_eq!(
        error.to_string(),
        "Codex response stopped after too many reasoning items without assistant or tool output",
    );
    let events: Vec<_> = frames[..frames.len() - 1]
        .iter()
        .map(String::as_str)
        .collect();
    assert!(matches!(
        replay_messages(ResponseMode::Ordinary, &events),
        Err(LlmError::ReasoningItemRunLimit)
    ));
}

#[test]
fn unusable_function_completions_do_not_reset_the_reasoning_run() {
    for arguments in [None, Some("{")] {
        let mut tool = json!({"type":"function_call","name":"status","call_id":"c1"});
        if let Some(arguments) = arguments {
            tool["arguments"] = arguments.into();
        }
        let mut frames = Vec::new();
        append_reasoning(&mut frames, 0, MAX_REASONING_ITEM_RUN);
        frames.push(completion(MAX_REASONING_ITEM_RUN, &tool));
        // An accepted duplicate still carries the original unusable input.
        frames.push(completion(
            MAX_REASONING_ITEM_RUN,
            &json!({"type":"function_call"}),
        ));
        append_reasoning(&mut frames, MAX_REASONING_ITEM_RUN + 1, 1);
        frames.push(TERMINAL.to_owned());
        let (mut conn, inbound, _outbound) = test_ws_conn_with_inbound_capacity(frames.len());
        queue_frames(&inbound, &frames);
        let result = conn.run_turn(
            &test_responses_config(),
            "ap-unusable-function",
            &PromptFixture::new().payload(),
            None,
            &mut NeverAbort,
            &mut |_| {},
            &mut |_| {},
        );
        assert!(matches!(result, Err(LlmError::ReasoningItemRunLimit)));
        assert_eq!(conn.inbound_rx.len(), 1, "late terminal remains unread");
        assert!(matches!(
            parse_frames(&frames, ResponseMode::Ordinary, &mut |_| {}),
            Err(LlmError::ReasoningItemRunLimit)
        ));
    }
}

#[test]
fn assistant_completion_can_replace_an_unusable_function_and_reset_the_run() {
    let mut frames = vec![completion(
        0,
        &json!({"type":"function_call","name":"status","call_id":"c1","arguments":"{"}),
    )];
    append_reasoning(&mut frames, 1, MAX_REASONING_ITEM_RUN);
    frames.push(completion(
        0,
        &json!({
            "type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]
        }),
    ));
    append_reasoning(&mut frames, MAX_REASONING_ITEM_RUN + 1, 1);
    frames.push(TERMINAL.to_owned());
    let state = parse_frames(&frames, ResponseMode::Ordinary, &mut |_| {})
        .expect("replacement assistant completion resets the run");
    assert_eq!(state.aggregate_assistant_text(), "answer");
    assert_eq!(state.response_id.as_deref(), Some("finished"));
}

#[test]
fn exact_reasoning_item_runs_allow_completed_assistant_and_tool_progress() {
    let mut frames = Vec::new();
    let mut start = 0;
    for progress in [
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}),
        json!({"type":"function_call","name":"status","call_id":"c1"}),
    ] {
        append_reasoning(&mut frames, start, MAX_REASONING_ITEM_RUN);
        let index = start + MAX_REASONING_ITEM_RUN;
        if progress["type"] == "function_call" {
            frames.push(
                json!({
                    "type":"response.function_call_arguments.delta",
                    "output_index":index,
                    "delta":"{}",
                })
                .to_string(),
            );
        }
        frames.push(completion(index, &progress));
        start += MAX_REASONING_ITEM_RUN + 1;
    }
    append_reasoning(&mut frames, start, MAX_REASONING_ITEM_RUN);
    frames.push(TERMINAL.to_owned());
    let (mut conn, inbound, _outbound) = test_ws_conn_with_inbound_capacity(frames.len());
    queue_frames(&inbound, &frames);
    let state = conn
        .run_turn(
            &test_responses_config(),
            "ap-reasoning-progress",
            &PromptFixture::new().payload(),
            None,
            &mut NeverAbort,
            &mut |_| {},
            &mut |_| {},
        )
        .expect("each run stopped at the inclusive limit");
    assert_eq!(state.response_id.as_deref(), Some("finished"));
    assert_eq!(state.aggregate_assistant_text(), "answer");
    assert_eq!(
        state.into_output_items().len(),
        3 * (MAX_REASONING_ITEM_RUN / 2) + 2
    );
}
