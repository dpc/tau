use super::*;
use crate::common::{MessageAccumulator, ToolCallAccumulator};

/// Only completed, bounded, structurally valid local output may authorize a
/// smaller-prefix attempt. Native errors and malformed local items keep their
/// existing terminal classification.
#[test]
fn empty_local_summary_has_narrow_typed_failure() {
    let mut reasoning = state(vec![]);
    reasoning.append_reasoning_summary_delta_at(0, "private");
    for state in [state(vec![]), reasoning] {
        let error = validate_narrative(state).expect_err("no narrative");
        assert_eq!(
            error.failure_kind(),
            Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
        );
        assert!(
            error.retry_decision().is_none(),
            "no adapter-side same-prefix retry"
        );
    }
    let error = validate_narrative(state(vec![OutputItemAccumulator::Compaction(None)]))
        .expect_err("wrong shape");
    assert_ne!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
    );
    assert_ne!(
        LlmError::InvalidResponse("native invalid output".to_owned()).failure_kind(),
        Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
    );
}

/// Create synthetic parser state for terminal-shape validation, without
/// pretending that these test-only slots passed stream accounting.
fn state(items: Vec<OutputItemAccumulator>) -> StreamState {
    let mut state = StreamState::new();
    state.output_items = items;
    state
}

/// Private compaction sums reasoning across items under the existing bound and
/// discards every display summary instead of leaking it into the narrative.
#[test]
fn local_summary_bounds_and_discards_multiple_reasoning_summaries() {
    let limit = tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES;
    for excess in [false, true] {
        let mut state = StreamState::new();
        state.append_reasoning_summary_delta_at(0, &"a".repeat(limit / 2));
        state.append_reasoning_summary_delta_at(
            2,
            &"b".repeat(limit - limit / 2 + usize::from(excess)),
        );
        state.append_message_delta_at(1, "narrative");
        let result = validate_narrative(state);
        if excess {
            assert!(matches!(result, Err(LlmError::InvalidResponse(_))));
        } else {
            assert_eq!(result.expect("exact bound").narrative, "narrative");
        }
    }
}

/// One bounded assistant narrative is accepted byte-for-byte. Empty,
/// multiple, oversized, and tool-bearing output must never reach history,
/// including tool artifacts ordinary inference would otherwise drop.
#[test]
fn local_summary_validates_complete_private_output() {
    let message = |text: String| {
        OutputItemAccumulator::Message(MessageAccumulator {
            text,
            ..Default::default()
        })
    };
    let text = "  Preserve these exact bytes.  ";
    assert!(matches!(
        validate_narrative(state(vec![message(text.to_owned())])),
        Ok(item) if item.narrative == text
    ));
    for items in [
        vec![],
        vec![message(" ".to_owned())],
        vec![message("a".to_owned()), message("b".to_owned())],
        vec![message(
            "x".repeat(tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES + 1),
        )],
        vec![
            message("valid text".to_owned()),
            OutputItemAccumulator::ToolCall(ToolCallAccumulator::new(
                tau_proto::ToolType::Function,
            )),
        ],
        vec![OutputItemAccumulator::Compaction(None)],
    ] {
        assert!(validate_narrative(state(items)).is_err());
    }
    let mut reasoning = state(vec![message("summary".to_owned())]);
    reasoning.append_reasoning_summary_delta_at(
        0,
        &"r".repeat(tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES + 1),
    );
    assert!(validate_narrative(reasoning).is_err());
}

/// Original-event validation rejects attempted tools before projection, so
/// overwriting the same output index later cannot hide a forbidden call.
/// An error with embedded item-shaped fields still belongs to the error parser.
#[test]
fn local_summary_rejects_forbidden_original_events_before_projection() {
    for item in [
        serde_json::json!({"type": "function_call", "name": ""}),
        serde_json::json!({"type": "custom_tool_call", "name": "run"}),
        serde_json::json!({"type": "web_search_call"}),
        serde_json::json!({"type": "message", "role": "user"}),
        serde_json::json!({"type": "message", "role": "assistant",
            "content": [{"type": "refusal", "refusal": "no"}]}),
        serde_json::json!({"type": "reasoning",
            "content": [{"type": "refusal", "refusal": "no"}]}),
        serde_json::json!({"type": "reasoning",
            "summary": [{"type": "refusal", "refusal": "no"}]}),
    ] {
        assert!(
            validate_event(&serde_json::json!({
                "type": "response.output_item.added", "output_index": 0, "item": item
            }))
            .is_err()
        );
        assert!(
            validate_event(&serde_json::json!({
                "type": "response.completed", "response": {"output": [item]}
            }))
            .is_err()
        );
        assert!(
            validate_event(&serde_json::json!({
                "type": "error", "code": "compaction_not_supported", "item": item
            }))
            .is_ok()
        );
    }
    for kind in [
        "response.function_call_arguments.delta",
        "response.web_search_call.in_progress",
    ] {
        assert!(validate_event(&serde_json::json!({"type": kind})).is_err());
    }
}

/// Discarding reasoning must not bypass its acceptance byte bound: both
/// opaque item payloads and aggregate terminal-only reasoning are bounded, as
/// is the combination of retained opaque items and streamed visible reasoning.
#[test]
fn local_summary_bounds_opaque_and_terminal_reasoning() {
    let reasoning = |size| {
        serde_json::json!({
            "type": "reasoning", "encrypted_content": "r".repeat(size)
        })
    };
    let limit = tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES;
    let huge = reasoning(limit + 1);
    for kind in ["response.output_item.added", "response.output_item.done"] {
        assert!(
            validate_event(&serde_json::json!({
                "type": kind, "output_index": 0, "item": huge
            }))
            .is_err()
        );
    }
    let medium = reasoning(limit / 2);
    assert!(
        validate_event(&serde_json::json!({
            "type": "response.completed", "response": {"output": [medium, medium]}
        }))
        .is_err()
    );
    let opaque = tau_proto::OpaqueProviderItem::from_raw_json(medium.to_string()).expect("opaque");
    let mut state = state(vec![
        OutputItemAccumulator::Reasoning(opaque),
        OutputItemAccumulator::Message(MessageAccumulator {
            text: "summary".to_owned(),
            ..Default::default()
        }),
    ]);
    state.append_reasoning_summary_delta_at(0, &"r".repeat(limit / 2));
    assert!(validate_narrative(state).is_err());
}
