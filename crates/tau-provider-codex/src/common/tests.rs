use super::*;

/// Only the typed 1009 close stops unchanged work; prose, other closes and EOF
/// retain transient policy even through nested diagnostic wrappers.
#[test]
fn message_size_close_is_terminal_without_token_overflow_authority() {
    use crate::attempt_failure::{
        AttemptFailureEvidence, TransportFailureKind, TransportPhase, WsTermination,
    };

    for code in [None, Some(1000), Some(1009), Some(1011), Some(4009)] {
        for wrappers in 0..=2 {
            let termination = WsTermination::CloseFrame {
                code,
                reason: Some("secret context_length_exceeded message too big 1009".to_owned()),
            };
            let mut error = LlmError::WsClosed(termination.clone());
            for _ in 0..wrappers {
                error = error.observed(AttemptFailureEvidence::transport(
                    TransportPhase::ResponseStream,
                    true,
                    TransportFailureKind::WebSocketTermination(termination.clone()),
                ));
            }
            let too_big = code == Some(1009);
            assert_eq!(error.retry_decision().is_none(), too_big);
            assert_eq!(
                error.failure_kind(),
                too_big.then_some(ProviderFailureKind::WebSocketMessageTooLarge)
            );
            assert_eq!(
                error.error_category(),
                if too_big {
                    tau_proto::ProviderErrorCategory::RequestRejected
                } else {
                    tau_proto::ProviderErrorCategory::Transport
                }
            );
            let public = crate::CodexError(error).to_string();
            assert!(!public.contains("secret"));
            assert!(!public.contains("context_length_exceeded"));
            assert_eq!(public.contains("1009 (message too big)"), too_big);
        }
    }
    assert!(
        LlmError::WsClosed(WsTermination::CleanEof)
            .retry_decision()
            .is_some()
    );
}

/// Display categories must use typed evidence, distinguish protocol from
/// network failure, and leave the existing retry and recovery classifiers
/// unchanged.
#[test]
fn provider_error_category_uses_typed_evidence_without_policy_changes() {
    use std::io as path_std_io;

    use tau_proto::ProviderErrorCategory as Category;
    use tau_provider::OutboundPhase;

    use crate::attempt_failure::{
        AttemptFailureEvidence, TransportFailureKind, TransportPhase, WsTermination,
    };

    let network = crate::test_network_policy();
    let target = "https://private.invalid/secret";
    let proxy = tau_provider::OutboundNetworkPolicy::from_environment(
        [("HTTP_PROXY".to_owned(), "http://proxy.invalid".to_owned())].into(),
        None,
    );
    let cases = [
        (
            LlmError::Outbound(network.request_error(target, OutboundPhase::Request)),
            Category::Transport,
        ),
        (
            LlmError::Outbound(network.deadline_error(target, OutboundPhase::Connect)),
            Category::Timeout,
        ),
        (
            LlmError::Outbound(network.protocol_error(target, OutboundPhase::Request)),
            Category::InvalidResponse,
        ),
        (
            LlmError::Outbound(
                proxy
                    .proxy_response_error("http://private.invalid/secret", 407)
                    .expect("proxy auth"),
            ),
            Category::Authentication,
        ),
        (
            LlmError::InvalidResponse("worker completion lock poisoned".to_owned()),
            Category::Unknown,
        ),
        (
            LlmError::Json(serde_json::from_str::<serde_json::Value>("{").expect_err("bad JSON")),
            Category::Unknown,
        ),
        (
            LlmError::Json(
                serde_json::to_value(BTreeMap::from([(vec![1_u8], 1)]))
                    .expect_err("invalid outgoing request map key"),
            ),
            Category::Unknown,
        ),
        (
            LlmError::WsClosed(WsTermination::CleanEof),
            Category::Transport,
        ),
        (
            LlmError::HttpStatus(401, "private body".to_owned()),
            Category::Authentication,
        ),
        (
            LlmError::HttpStatusRetryAfter(403, "private body".to_owned(), Duration::from_secs(1)),
            Category::Authentication,
        ),
        (
            LlmError::HttpStatus(400, String::new()),
            Category::RequestRejected,
        ),
        (
            LlmError::Io(path_std_io::Error::other("worker spawn failed")),
            Category::Unknown,
        ),
        (
            LlmError::HttpStatus(500, "network timeout authentication failed".to_owned()),
            Category::Unknown,
        ),
        (
            LlmError::StreamError {
                body: "network timeout authentication failed".to_owned(),
                code: None,
                retry_after: None,
            },
            Category::Unknown,
        ),
        (
            LlmError::Outbound(network.request_error(target, OutboundPhase::Request)).observed(
                AttemptFailureEvidence::transport(
                    TransportPhase::PreUpgrade,
                    false,
                    TransportFailureKind::Outbound,
                ),
            ),
            Category::Transport,
        ),
    ];
    for (error, expected) in cases {
        let retry_before = error.retry_decision();
        let failure_before = error.failure_kind();
        assert_eq!(error.error_category(), expected);
        assert_eq!(error.retry_decision(), retry_before);
        assert_eq!(error.failure_kind(), failure_before);
        assert!(!error.error_category().description().contains("private"));
    }
}

/// Tool-path classification must match materialized callable output without
/// confusing empty, invalid-name, or ordinary text accumulators with tools.
#[test]
fn produced_tool_call_matches_materialized_output() {
    let mut state = StreamState::new();
    assert!(!state.produced_tool_call());
    for tool_type in [tau_proto::ToolType::Function, tau_proto::ToolType::Custom] {
        state.output_items.clear();
        state
            .output_items
            .push(OutputItemAccumulator::ToolCall(ToolCallAccumulator::new(
                tool_type,
            )));
        assert!(!state.produced_tool_call());
        state.tool_call_at_mut(0, tool_type).name = "test_tool".to_owned();
        assert!(state.produced_tool_call());
        state.tool_call_at_mut(0, tool_type).name = "x".repeat(tau_proto::ToolName::MAX_LEN + 1);
        assert!(!state.produced_tool_call());
    }
}

/// Canonical HTTP model absence must terminalize 400/403/404 without confusing
/// bearer recovery, overload, contradictory transient codes, or echoed prose.
#[test]
fn http_model_not_found_preserves_status_and_identifier_precedence() {
    for body in [
        r#"{"error":{"code":"model_not_found","type":"invalid_request_error"}}"#,
        r#"{"code":"unknown_outer","response":{"error":{"code":"model_not_found"}}}"#,
    ] {
        for status in [400, 403, 404] {
            for error in [
                LlmError::HttpStatus(status, body.to_owned()),
                LlmError::HttpStatusRetryAfter(status, body.to_owned(), Duration::from_secs(12)),
            ] {
                assert_eq!(error.retry_decision(), None);
                assert_eq!(
                    error.failure_kind(),
                    Some(ProviderFailureKind::RequestRejected)
                );
                assert_eq!(
                    error.error_category(),
                    tau_proto::ProviderErrorCategory::RequestRejected
                );
                assert!(!error.is_canonical_unauthorized());
            }
        }
        for (status, class) in [(401, RetryClass::Auth), (503, RetryClass::Overload)] {
            let error = LlmError::HttpStatus(status, body.to_owned());
            assert_eq!(error.retry_decision().expect("retry").class, class);
            assert_eq!(error.failure_kind(), None);
            assert_eq!(error.is_canonical_unauthorized(), status == 401);
        }
    }
    for body in [
        r#"{"message":"model_not_found"}"#,
        r#"{"echo":{"code":"model_not_found"}}"#,
        r#"{"error":{"code":"model_not_found_extra"}}"#,
    ] {
        let error = LlmError::HttpStatus(403, body.to_owned());
        assert_eq!(
            error.retry_decision().expect("auth retry").class,
            RetryClass::Auth
        );
        assert_eq!(error.failure_kind(), None);
    }
    let transient = LlmError::HttpStatus(
        403,
        r#"{"code":"model_not_found","error":{"type":"policy_capacity_unavailable"}}"#.to_owned(),
    );
    assert_eq!(
        transient.retry_decision().expect("capacity retry").class,
        RetryClass::Overload
    );
    assert_eq!(transient.failure_kind(), None);
    let context = LlmError::HttpStatus(
        403,
        r#"{"code":"model_not_found","error":{"code":"context_length_exceeded"}}"#.to_owned(),
    );
    assert_eq!(context.retry_decision(), None);
    assert_eq!(
        context.failure_kind(),
        Some(ProviderFailureKind::ContextWindowExceeded)
    );
}

/// Only the canonical HTTP status can authorize credential recovery; provider
/// prose and structured stream codes cannot impersonate a 401.
#[test]
fn canonical_unauthorized_requires_exact_http_status() {
    assert!(LlmError::HttpStatus(401, String::new()).is_canonical_unauthorized());
    assert!(
        LlmError::HttpStatusRetryAfter(401, String::new(), Duration::from_secs(1))
            .is_canonical_unauthorized()
    );
    assert!(!LlmError::HttpStatus(403, "401 Unauthorized".to_owned()).is_canonical_unauthorized());
    assert!(
        !LlmError::StreamError {
            body: "HTTP 401".to_owned(),
            code: Some("unauthorized".to_owned()),
            retry_after: None,
        }
        .is_canonical_unauthorized()
    );
    let disguised_terminal =
        LlmError::HttpStatus(401, r#"{"error":{"code":"invalid_prompt"}}"#.to_owned());
    assert_eq!(
        disguised_terminal
            .retry_decision()
            .expect("canonical 401 remains recoverable")
            .class,
        RetryClass::Auth
    );
}

/// Contradictory private-route cached input is clamped identically in the
/// legacy counter and normalized cache observation.
#[test]
fn usage_clamps_legacy_and_nested_cache_reads_together() {
    let mut state = StreamState::new();
    state.input_tokens = Some(100);
    state.cached_tokens = Some(200);
    state.output_tokens = Some(0);

    let usage = state.usage().expect("usage");

    assert_eq!(usage.prompt_cached_tokens, 100);
    assert_eq!(
        usage.cache.as_deref().and_then(|cache| cache.read_tokens),
        Some(100)
    );
}
use crate::responses as path_crate_responses;

/// Provider usage preserves an explicitly reported all-zero record while
/// retaining complete field absence as unavailable.
#[test]
fn stream_usage_distinguishes_absent_from_zero() {
    let mut state = StreamState::new();
    assert_eq!(state.usage(), None);

    state.input_tokens = Some(0);
    state.cached_tokens = Some(0);
    state.output_tokens = Some(0);
    let usage = state.usage().expect("reported zero usage");
    assert_eq!(usage.prompt_sent_tokens, 0);
    assert_eq!(usage.prompt_cached_tokens, 0);
    assert_eq!(usage.response_received_tokens, 0);
}

/// Ensures shared outbound categories retain their intended scheduler cadence
/// at the Codex adapter boundary.
#[test]
fn outbound_categories_map_to_retry_classes() {
    use tau_provider::OutboundErrorKind as Kind;

    for (kind, expected) in [
        (Kind::InvalidConfiguration, RetryClass::Auth),
        (Kind::ProxyAuthentication, RetryClass::Auth),
        (Kind::Transport, RetryClass::Transport),
        (Kind::Deadline, RetryClass::Transport),
        (Kind::Protocol, RetryClass::Transport),
    ] {
        assert_eq!(outbound_retry_class(kind), expected, "{kind:?}");
    }
}

/// A conflict is transient at the generic HTTP boundary. WebSocket capability
/// failures are classified separately from status 409.
#[test]
fn http_conflict_is_retryable_transport_failure() {
    let decision = LlmError::HttpStatus(409, String::new())
        .retry_decision()
        .expect("HTTP 409 should remain retryable");

    assert_eq!(decision.class, RetryClass::Transport);
}

#[test]
fn into_output_items_drops_nameless_accumulator_artifacts() {
    // The streaming paths eagerly extend `tool_calls` from
    // argument-delta events so the index stays addressable. If
    // the matching name-carrying event never arrives (partial
    // item, reasoning noise, stream cancellation), the slot stays
    // nameless. Shipping it downstream would trigger a visible
    // `invalid_tool` rejection in the harness and confuse the
    // model, which never intended a second tool call.
    let mut state = StreamState::new();
    state
        .tool_call_at_mut(0, tau_proto::ToolType::Function)
        .arguments_json
        .push_str("{\"stray\": \"delta\"}");
    {
        let mut call = state.tool_call_at_mut(1, tau_proto::ToolType::Function);
        call.id = "call_real".into();
        call.name = "shell".into();
        call.arguments_json = "{\"command\":\"ls\"}".into();
    }

    let items = state.into_output_items();
    assert_eq!(items.len(), 1, "nameless accumulator must be dropped");
    let tau_proto::ContextItem::ToolCall(call) = &items[0] else {
        panic!("expected tool call item");
    };
    assert_eq!(call.call_id.as_str(), "call_real");
    assert_eq!(call.name.as_str(), "shell");
}

/// Terminal extraction must move Responses message text and raw replay sidecars
/// from the accumulator into the canonical durable item.
#[test]
fn into_output_items_moves_message_and_raw_sidecar_buffers() {
    let text = "m".repeat(4_096);
    let raw = format!(r#"{{"type":"message","value":"{}"}}"#, "r".repeat(4_096));
    let text_pointer = text.as_ptr();
    let raw_pointer = raw.as_ptr();
    let mut state = StreamState::new();
    state
        .output_items
        .push(OutputItemAccumulator::Message(MessageAccumulator {
            text,
            phase: Some(tau_proto::MessagePhase::FinalAnswer),
            completed_text_part: true,
            part_starts: Vec::new(),
            responses_raw_json: Some(raw),
            citations: Vec::new(),
        }));

    let items = state.into_output_items();
    let ContextItem::Message(message) = &items[0] else {
        panic!("terminal projection must retain the message");
    };
    let tau_proto::ContentPart::Text { text } = &message.content[0] else {
        panic!("assistant content must be text");
    };
    assert_eq!(text.as_ptr(), text_pointer);
    assert_eq!(
        message
            .responses_raw_json
            .as_deref()
            .expect("raw Responses sidecar")
            .as_ptr(),
        raw_pointer
    );
}

/// Custom-tool terminal extraction must move the provider text directly into
/// the typed CBOR argument instead of retaining a second string allocation.
#[test]
fn into_output_items_moves_custom_tool_payload_buffer() {
    let arguments = "custom payload ".repeat(512);
    let arguments_pointer = arguments.as_ptr();
    let mut state = StreamState::new();
    {
        let mut call = state.tool_call_at_mut(0, tau_proto::ToolType::Custom);
        call.id = "custom-1".to_owned();
        call.name = "shell".to_owned();
        call.arguments_json = arguments;
    }

    let items = state.into_output_items();
    let ContextItem::ToolCall(call) = &items[0] else {
        panic!("terminal projection must retain the custom tool call");
    };
    let tau_proto::CborValue::Text(arguments) = &call.arguments else {
        panic!("custom tool input must remain typed text");
    };
    assert_eq!(arguments.as_ptr(), arguments_pointer);
    assert!(call.raw_arguments_json.is_none());
}

/// Ensures Responses function/custom-tool input streams contribute only
/// content-free bytes to provider-owned response stats.
#[test]
fn non_visible_output_bytes_counts_streamed_tool_input_bytes() {
    let mut state = StreamState::new();
    state
        .tool_call_at_mut(0, tau_proto::ToolType::Function)
        .arguments_json
        .push_str("{\"path\":\"Cargo.toml\"}");
    state
        .tool_call_at_mut(1, tau_proto::ToolType::Custom)
        .arguments_json
        .push_str("raw custom input");

    assert_eq!(
        state.non_visible_output_bytes(),
        "{\"path\":\"Cargo.toml\"}".len() as u64 + "raw custom input".len() as u64,
    );
}

/// Ensures live response progress is based on lower-layer received bytes before
/// semantic parsing, so a provider that delays complete items still advances
/// the byte counter as soon as the transport yields data.
#[test]
fn response_bytes_received_counts_transport_bytes_before_semantic_parsing() {
    let mut state = StreamState::new();

    state.record_transport_response_bytes(4096);

    assert_eq!(state.response_bytes_received(), 4096);
    assert_eq!(state.non_visible_output_bytes(), 0);
}

/// A discarded no-semantic repair attempt still contributes to the logical
/// prompt's cumulative transport-byte counter.
#[test]
fn response_bytes_received_carries_discarded_recovery_attempt() {
    let mut state = StreamState::new();
    state.carry_transport_response_bytes(41);
    state.record_transport_response_bytes(17);
    assert_eq!(state.response_bytes_received(), 58);
}

/// Quota and transport-only observations do not prohibit safe bounded repair,
/// while any model output item does.
#[test]
fn semantic_progress_excludes_transport_and_includes_output_items() {
    let mut state = StreamState::new();
    state.record_transport_response_bytes(100);
    assert!(!state.has_semantic_progress());
    let item = serde_json::json!({"type": "future"});
    state.set_unknown_provider_item_at(0, &item, item.to_string());
    assert!(state.has_semantic_progress());
}

/// First-output timing includes typed user-facing/model-authored material while
/// excluding replay-only ids, compaction, unknown items, and empty slots.
#[test]
fn timed_semantic_output_has_narrow_metric_categories() {
    let mut state = StreamState::new();
    state.reserve_output_item_at(0);
    let unknown = serde_json::json!({"type": "future"});
    state.set_unknown_provider_item_at(1, &unknown, unknown.to_string());
    state.start_compaction_item_at(2);
    state.tool_call_at_mut(3, tau_proto::ToolType::Function).id = "call-only".to_owned();
    assert!(!state.has_timed_semantic_output());

    state
        .tool_call_at_mut(3, tau_proto::ToolType::Function)
        .name = "lookup".to_owned();
    assert!(state.has_timed_semantic_output());

    let mut assistant = StreamState::new();
    assistant.append_message_delta_at(0, "hello");
    assert!(assistant.has_timed_semantic_output());

    let mut summary = StreamState::new();
    summary.append_reasoning_summary_delta_at(0, "why");
    assert!(summary.has_timed_semantic_output());

    let mut arguments = StreamState::new();
    arguments
        .tool_call_at_mut(0, tau_proto::ToolType::Function)
        .arguments_json
        .push_str("{\"q\":");
    assert!(arguments.has_timed_semantic_output());

    let mut custom = StreamState::new();
    custom
        .tool_call_at_mut(0, tau_proto::ToolType::Custom)
        .arguments_json
        .push_str("raw input");
    assert!(custom.has_timed_semantic_output());

    let mut opaque = StreamState::new();
    let reasoning = serde_json::json!({
        "type": "reasoning",
        "id": "reasoning-1",
        "encrypted_content": "opaque"
    });
    opaque.set_reasoning_item_at(0, &reasoning, reasoning.to_string());
    assert!(opaque.has_timed_semantic_output());
}

/// Replacing one provider-indexed slot must subtract the old slot's cached
/// visible/non-visible bytes and semantic classification before adding the new
/// variant.
#[test]
fn indexed_slot_replacement_reconciles_cached_aggregates() {
    let mut state = StreamState::new();
    state.append_message_delta_at(0, "🙂");
    assert_eq!(state.assistant_text_bytes(), 4);
    assert_eq!(state.non_visible_output_bytes(), 0);
    assert!(state.has_timed_semantic_output());

    state
        .tool_call_at_mut(0, tau_proto::ToolType::Custom)
        .arguments_json
        .push_str("abc");
    assert_eq!(state.assistant_text_bytes(), 0);
    assert_eq!(state.non_visible_output_bytes(), 3);
    assert!(state.has_semantic_progress());
    assert!(state.has_timed_semantic_output());

    state.start_compaction_item_at(0);
    assert_eq!(state.assistant_text_bytes(), 0);
    assert_eq!(state.non_visible_output_bytes(), 0);
    assert!(state.has_semantic_progress());
    assert!(!state.has_timed_semantic_output());
}

/// Compact output extraction must reject an additional materialized item
/// before cloning retained payloads, while preserving empty stream artifacts.
#[test]
fn compact_output_extraction_validates_projected_shape_before_consuming() {
    let mut malformed = StreamState::new();
    malformed
        .output_items
        .push(OutputItemAccumulator::Message(MessageAccumulator {
            text: "x".repeat(1024 * 1024),
            ..MessageAccumulator::default()
        }));
    malformed
        .output_items
        .push(OutputItemAccumulator::Compaction(Some(
            tau_proto::OpaqueProviderItem::from_raw_json(r#"{"type":"compaction"}"#)
                .expect("valid compaction item"),
        )));
    assert!(malformed.into_single_compaction_item().is_none());

    let mut valid = StreamState::new();
    valid.output_items.push(OutputItemAccumulator::Empty);
    valid
        .output_items
        .push(OutputItemAccumulator::Compaction(None));
    let raw_json = format!(
        r#"{{"type":"compaction","value":"{}"}}"#,
        "x".repeat(1024 * 1024)
    );
    let raw_json_ptr = raw_json.as_ptr();
    valid
        .output_items
        .push(OutputItemAccumulator::Compaction(Some(
            tau_proto::OpaqueProviderItem::from_raw_json(raw_json).expect("valid compaction item"),
        )));

    let extracted = valid
        .into_single_compaction_item()
        .expect("one completed compaction item should extract");
    assert_eq!(
        extracted.raw_json().as_ptr(),
        raw_json_ptr,
        "consuming extraction must move rather than clone retained payloads"
    );
}

/// A summary at any index still disqualifies native standalone compaction, even
/// when the first summary entry is empty and the opaque compact item is valid.
#[test]
fn compact_output_extraction_rejects_later_reasoning_summary() {
    for summary in ["", "private"] {
        let mut state = StreamState::new();
        let compact = serde_json::json!({"type": "compaction"});
        state.set_compaction_item_at(0, &compact, compact.to_string());
        state.append_reasoning_summary_delta_at(0, "");
        state.append_reasoning_summary_delta_at(2, summary);
        assert_eq!(state.single_compaction_item().is_some(), summary.is_empty());
        assert_eq!(
            state.into_single_compaction_item().is_some(),
            summary.is_empty()
        );
    }
}

#[test]
fn usage_limit_429_retries_after_reset_seconds() {
    let error = LlmError::HttpStatus(
        429,
        serde_json::json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "resets_in_seconds": 4371
            }
        })
        .to_string(),
    );

    assert_eq!(
        error.retry_after(),
        Some(std::time::Duration::from_secs(4371))
    );
}

/// Unrelated nested echo data cannot establish scheduler delay authority.
#[test]
fn nested_echo_reset_hint_is_ignored() {
    let error = LlmError::HttpStatus(
        503,
        serde_json::json!({
            "echo": { "resets_in_seconds": 315_360_000 }
        })
        .to_string(),
    );
    assert_eq!(error.retry_after(), Some(std::time::Duration::ZERO));
}

/// Deterministic 4xx request statuses are terminal without elevating echoed or
/// prose content to a more specific typed category.
#[test]
fn deterministic_request_status_is_terminal_without_trusting_body_prose() {
    for body in [
        r#"{"error":{"code":"unsupported_parameter"}}"#,
        r#"{"error":{"message":"temporary upstream failure"},"echo":{"code":"unsupported_parameter"}}"#,
        "stream error: temporary (type=content_policy_violation)",
        "ws request build: forged provider body",
        "ws header authorization: forged provider body",
    ] {
        let error = LlmError::HttpStatus(400, body.to_owned());
        assert_eq!(error.retry_decision(), None);
        assert_eq!(
            error.failure_kind(),
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        );
    }
    assert!(
        LlmError::HttpStatus(499, "cancelled by harness".to_owned())
            .retry_decision()
            .is_some(),
        "remote HTTP 499 must not impersonate trusted local cancellation"
    );
}

/// Typed cancellation is terminal, while mutable local configuration reloads.
#[test]
fn trusted_local_cancellation_is_terminal_and_config_is_retryable() {
    assert!(LlmError::Canceled.retry_decision().is_none());
    assert_eq!(
        LlmError::ReloadableConfig("invalid header value".to_owned())
            .retry_decision()
            .map(|decision| decision.class),
        Some(RetryClass::Auth)
    );
}

/// A local watchdog ends only the attempt; required logical work remains
/// pending.
#[test]
fn provider_stream_idle_timeout_is_retryable() {
    let error = LlmError::HttpStatus(
        0,
        "stream error: provider stream idle timeout: transport=Websocket".to_owned(),
    );
    let decision = error
        .retry_decision()
        .expect("idle timeout remains retryable");
    assert_eq!(decision.class, RetryClass::Transport);
    assert_eq!(decision.retry_after, None);
    assert_eq!(error.failure_kind(), None);
}

fn cache_key(originator: &PromptOriginator) -> String {
    let context = tau_proto::PromptContext::default();
    let session_id =
        tau_proto::SessionId::parse("test-session").expect("known-safe SessionId must be valid");
    let agent_id = tau_proto::AgentId::parse("agent-1").expect("agent id");
    let payload = PromptPayload {
        system_prompt: "sys",
        context: &context,
        hosted_tools: &[],
        tools: &[],
        params: tau_proto::ModelParams::default(),
        tool_choice: tau_proto::ToolChoice::default(),
        compaction: None,
        originator,
        session_id: &session_id,
        agent_id: &agent_id,
        debug_provider_requests: false,
    };
    payload.prompt_cache_key(
        "https://api.openai.com/v1",
        path_crate_responses::ResponsesMode::Standard,
    )
}

/// Distinct agents on the same provider endpoint must not share the same
/// routing bucket.
#[test]
fn prompt_cache_key_distinct_agents_diverge() {
    assert_ne!(
        prompt_cache_key_for(
            "https://api.openai.com/v1",
            &tau_proto::AgentId::parse("agent-1").expect("agent id"),
            crate::responses::ResponsesMode::Standard,
        ),
        prompt_cache_key_for(
            "https://api.openai.com/v1",
            &tau_proto::AgentId::parse("agent-2").expect("agent id"),
            crate::responses::ResponsesMode::Standard,
        ),
    );
}

/// Distinct provider endpoints must not share the same routing bucket,
/// even for the same agent lifetime.
#[test]
fn prompt_cache_key_distinct_base_urls_diverge() {
    assert_ne!(
        prompt_cache_key_for(
            "https://api.openai.com/v1",
            &tau_proto::AgentId::parse("agent-1").expect("agent id"),
            crate::responses::ResponsesMode::Standard,
        ),
        prompt_cache_key_for(
            "https://chatgpt.com/backend-api",
            &tau_proto::AgentId::parse("agent-1").expect("agent id"),
            crate::responses::ResponsesMode::Standard,
        ),
    );
}

/// Opposite Responses protocol surfaces must never share a durable provider
/// cache/thread identity for the same endpoint and agent.
#[test]
fn prompt_cache_key_separates_responses_modes() {
    let agent = tau_proto::AgentId::parse("agent-1").expect("agent id");
    let standard = prompt_cache_key_for(
        "https://chatgpt.com/backend-api",
        &agent,
        path_crate_responses::ResponsesMode::Standard,
    );
    let lite = prompt_cache_key_for(
        "https://chatgpt.com/backend-api",
        &agent,
        path_crate_responses::ResponsesMode::LiteCompatibility,
    );

    assert_ne!(standard, lite);
}

/// Prompt originator must not split cache buckets for the same agent. A
/// delegated sub-agent can receive direct extension-originated turns and later
/// user-originated manager relay messages; both must keep the same provider
/// cache key so the target agent's context stays warm.
#[test]
fn prompt_cache_key_ignores_originator_bucket() {
    let ext = PromptOriginator::Extension {
        name: tau_proto::ExtensionName::parse("__harness__")
            .expect("test extension name must satisfy the identifier grammar"),
        query_id: "delegate-1".into(),
    };
    let user_key = cache_key(&PromptOriginator::User);
    let ext_key = cache_key(&ext);
    assert_eq!(user_key, ext_key);
    assert!(uuid::Uuid::parse_str(&ext_key).is_ok());
}

/// Extension identity and query id are provenance only; neither should alter
/// the wire cache key for a fixed agent.
#[test]
fn prompt_cache_key_ignores_extension_identity_and_query_id() {
    let delegate = PromptOriginator::Extension {
        name: tau_proto::ExtensionName::parse("__harness__")
            .expect("test extension name must satisfy the identifier grammar"),
        query_id: "q-1".into(),
    };
    let websearch = PromptOriginator::Extension {
        name: tau_proto::ExtensionName::parse("websearch")
            .expect("test extension name must satisfy the identifier grammar"),
        query_id: "q-2".into(),
    };
    assert_eq!(cache_key(&delegate), cache_key(&websearch));
}

/// The incident's exact stream code is a typed terminal failure even though
/// status-zero stream transport failures normally remain retryable.
#[test]
fn context_length_stream_error_is_terminal_and_typed() {
    let error = LlmError::ProviderFailure(
        tau_proto::ProviderFailureKind::ContextWindowExceeded,
        "stream error: maximum context reached (type=context_length_exceeded)".to_owned(),
    );
    assert_eq!(error.retry_decision(), None);
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );
}

/// Canonical non-2xx Responses error envelopes must bypass retry scheduling,
/// while transient throttling continues to use its existing retry class.
#[test]
fn canonical_http_context_rejection_is_terminal_without_terminalizing_throttle() {
    let context = LlmError::HttpStatus(
        400,
        r#"{"error":{"code":"context_length_exceeded"}}"#.to_owned(),
    );
    assert_eq!(context.retry_decision(), None);
    assert_eq!(
        context.failure_kind(),
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );

    let throttle = LlmError::HttpStatus(
        429,
        r#"{"error":{"code":"rate_limit_exceeded"}}"#.to_owned(),
    );
    assert_eq!(
        throttle.retry_decision().map(|decision| decision.class),
        Some(tau_provider::retry_policy::RetryClass::Throttle)
    );
    assert_eq!(throttle.failure_kind(), None);
}

/// Canonical context exhaustion outranks even an exact 401 status, while the
/// status alone remains credential-recovery authority.
#[test]
fn canonical_http_context_rejection_outranks_unauthorized_status() {
    let error = LlmError::HttpStatus(
        401,
        r#"{
            "code":"new_outer_code",
            "response":{"error":{"type":"context_length_exceeded"}}
        }"#
        .to_owned(),
    );
    assert_eq!(error.retry_decision(), None);
    assert!(error.is_canonical_unauthorized());
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );
}

/// The HTTP classifier must inspect the complete canonical identifier family:
/// an unfamiliar outer code cannot hide a later known throttling code.
#[test]
fn http_classifier_uses_later_known_canonical_identifier() {
    let error = LlmError::HttpStatus(
        499,
        r#"{
            "code":"new_outer_code",
            "response":{"error":{"type":"rate_limit_exceeded"}}
        }"#
        .to_owned(),
    );
    assert_eq!(
        error.retry_decision().map(|decision| decision.class),
        Some(RetryClass::Throttle)
    );
}

/// Transient override considers both canonical identifiers but never trusts an
/// echoed identifier outside the provider error envelope.
#[test]
fn deterministic_status_transient_override_uses_only_canonical_fields() {
    let canonical = LlmError::HttpStatus(
        400,
        r#"{"error":{"type":"invalid_request_error","code":"rate_limit_exceeded"}}"#.to_owned(),
    );
    assert!(canonical.retry_decision().is_some());
    assert_eq!(canonical.failure_kind(), None);

    let echoed = LlmError::HttpStatus(
        400,
        r#"{"error":{"message":"rejected"},"echo":{"code":"rate_limit_exceeded"}}"#.to_owned(),
    );
    assert_eq!(echoed.retry_decision(), None);
    assert_eq!(
        echoed.failure_kind(),
        Some(tau_proto::ProviderFailureKind::RequestRejected)
    );
}

/// Exact Codex throttle/account identifiers retain structured advice and select
/// the shared account/profile cooldown, including HTTP 503 rather than
/// overload.
#[test]
fn maintenance_http_codes_preserve_shared_retry_policy() {
    for (code, class) in [
        ("slow_down", RetryClass::Throttle),
        ("credit_balance_exhausted", RetryClass::Account),
        ("organization_spend_limit_exceeded", RetryClass::Account),
        ("project_spend_limit_exceeded", RetryClass::Account),
    ] {
        for status in [400, 429, 503] {
            let body = serde_json::json!({"error": {
                "code": code, "message": "private canary; try in 999 seconds"
            }})
            .to_string();
            for hint in [None, Some(Duration::from_secs(12))] {
                let error = match hint {
                    Some(hint) => LlmError::HttpStatusRetryAfter(status, body.clone(), hint),
                    None => LlmError::HttpStatus(status, body.clone()),
                };
                let decision = error.retry_decision().expect("recognized retry class");
                assert_eq!(decision.class, class, "{status}: {code}");
                assert_eq!(decision.retry_after, hint);
                assert!(decision.class.shares_cooldown());
                assert_eq!(error.failure_kind(), None);
                assert!(
                    !crate::CodexError(error)
                        .to_string()
                        .contains("private canary")
                );
            }
        }
    }
}

/// Only canonical misalignment codes at the documented HTTP 400/403 boundary
/// terminalize; retry advice, prose and echoes cannot change that authority.
#[test]
fn http_misalignment_policy_is_terminal_only_at_supported_boundary() {
    for status in [400, 403] {
        let error = LlmError::HttpStatusRetryAfter(
            status,
            r#"{"error":{"code":"misalignment_policy_violation","message":"private canary"}}"#
                .to_owned(),
            Duration::from_secs(12),
        );
        assert_eq!(error.retry_decision(), None);
        assert_eq!(
            error.failure_kind(),
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        );
        assert!(
            !crate::CodexError(error)
                .to_string()
                .contains("private canary")
        );
    }
    for body in [
        r#"{"error":{"message":"misalignment_policy_violation"}}"#,
        r#"{"echo":{"code":"misalignment_policy_violation"}}"#,
        r#"{"error":{"code":"Misalignment_Policy_Violation"}}"#,
        r#"{"error":{"code":"slow_down","type":"misalignment_policy_violation"}}"#,
    ] {
        let error = LlmError::HttpStatus(403, body.to_owned());
        assert!(error.retry_decision().is_some(), "{body}");
        assert_eq!(error.failure_kind(), None);
    }
    let error = LlmError::HttpStatus(
        503,
        r#"{"error":{"code":"misalignment_policy_violation"}}"#.to_owned(),
    );
    assert_eq!(
        error.retry_decision().expect("transient").class,
        RetryClass::Overload
    );
}
