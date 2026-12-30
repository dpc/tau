use reqwest::header::{HeaderMap, HeaderValue};
use sha2::{Digest as _, Sha256};

use super::*;

fn context(enabled: bool) -> CompactFailureCaptureContext {
    CompactFailureCaptureContext {
        session_id: tau_proto::SessionId::parse("session-test").expect("session"),
        agent_prompt_id: Some(tau_proto::AgentPromptId::parse("prompt-test").expect("prompt")),
        enabled,
        credentials: vec![b"credential-value".to_vec()],
        sink: None,
        body_chunk_observer: None,
    }
}

fn captured_record(
    context: &CompactFailureCaptureContext,
    status: u16,
    headers: &HeaderMap,
    body: CapturedBody,
) -> serde_json::Value {
    let mut captured = None;
    context.submit_with(status, headers, body, |capture| captured = Some(capture));
    let capture = captured.expect("enabled capture");
    assert_eq!(
        capture.class(),
        ProviderDebugCaptureClass::CompactHttpFailure
    );
    serde_json::from_slice(capture.json()).expect("capture JSON")
}

/// A complete compact rejection must retain causal status, allowlisted
/// correlation, bounded parsed fields, exact body bytes, and full-body hash
/// while removing only configured credentials.
#[test]
fn complete_failure_capture_preserves_forensic_evidence() {
    let wire_body = br#"{"error":{"code":"bad_request","type":"invalid_request","param":"input","message":"credential-value rejected"}}"#;
    let mut accumulator = BodyCapture::new(MAX_CREDENTIAL_BYTES - 1);
    accumulator.push(wire_body);
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/json".parse().expect("header"));
    headers.insert("retry-after", "7".parse().expect("header"));
    headers.insert("x-request-id", "request-7".parse().expect("header"));
    headers.insert("request-id", "request-8".parse().expect("header"));
    headers.insert("openai-request-id", "request-9".parse().expect("header"));
    headers.insert(
        "authorization",
        "credential-value".parse().expect("unlisted header"),
    );

    let record = captured_record(&context(true), 400, &headers, accumulator.finish(true));

    assert!(!record.to_string().contains("credential-value"));
    assert_eq!(record["schema_version"], 0);
    assert_eq!(record["backend"]["transport"], "unary_http");
    assert_eq!(record["http"]["status"], 400);
    assert_eq!(
        record["http"]["headers"]["x_request_id"]["utf8"],
        "request-7"
    );
    assert_eq!(record["http"]["headers"]["request_id"]["utf8"], "request-8");
    assert_eq!(
        record["http"]["headers"]["openai_request_id"]["utf8"],
        "request-9"
    );
    assert!(record["http"]["headers"].get("authorization").is_none());
    assert_eq!(record["body"]["decoded_bytes_received"], wire_body.len());
    assert_eq!(record["body"]["complete"], true);
    assert_eq!(record["body"]["truncated"], false);
    assert_eq!(record["body"]["sha256_coverage"], "complete_decoded_body");
    assert_eq!(
        record["body"]["sha256_decoded_received"],
        format!("{:x}", Sha256::digest(wire_body))
    );
    let retained = BASE64_STANDARD
        .decode(
            record["body"]["redacted_decoded_prefix_base64"]
                .as_str()
                .expect("base64"),
        )
        .expect("decode");
    let expected = br#"{"error":{"code":"bad_request","type":"invalid_request","param":"input","message":"<redacted-credential> rejected"}}"#;
    assert_eq!(retained, expected);
    assert_eq!(record["body"]["retained_bytes"], expected.len());
    let message = &record["body"]["parsed_error"]["message"];
    assert_eq!(message["original_bytes"], 25);
    assert_eq!(message["original_unicode_scalars"], 25);
    assert_eq!(message["retained_bytes"], 30);
    assert_eq!(message["retained_unicode_scalars"], 30);
    assert_eq!(
        record["body"]["parsed_error"]["code"]["utf8"],
        "bad_request"
    );
    assert_eq!(
        record["body"]["parsed_error"]["message"]["utf8"],
        "<redacted-credential> rejected"
    );
}

/// Raw credential replacement can invalidate JSON outside a string. Parse
/// before replacement, but never infer fields from a valid-looking prefix.
#[test]
fn parsed_fields_require_the_complete_original_body() {
    let mut capture = context(true);
    capture.credentials = vec![b"12345".to_vec()];
    let mut bytes = br#"{"status":12345,"error":{"message":"account 12345"}}"#.to_vec();
    let mut body = capture.body_capture();
    body.push(&bytes);
    let record = captured_record(&capture, 400, &HeaderMap::new(), body.finish(true));
    assert_eq!(
        record["body"]["parsed_error"]["message"]["utf8"],
        "account <redacted-credential>"
    );

    bytes.resize(MAX_RETAINED_BODY_BYTES, b' ');
    let mut body = capture.body_capture();
    body.push(&bytes);
    let record = captured_record(&capture, 400, &HeaderMap::new(), body.finish(true));
    assert_eq!(record["body"]["complete"], true);
    assert_eq!(record["body"]["truncated"], true);
    assert!(record["body"].get("parsed_error").is_none());
}

/// JSON-decoded parsed fields must redact escaped configured credentials before
/// bounding both exported representations while preserving honest size
/// metadata.
#[test]
fn parsed_fields_redact_decoded_credentials_before_bounding() {
    let api_key = b"key-secret";
    let account_id = b"acct-secret";
    let code_prefix = "x".repeat(MAX_PARSED_IDENTIFIER_SCALARS - api_key.len() - 1);
    let message_prefix = "m".repeat(MAX_PARSED_MESSAGE_SCALARS - account_id.len() - 1);
    let wire_body = format!(
        r#"{{"error":{{"code":"{code_prefix}\u006bey-secret","type":"\u0061cct-secret type","param":"param \u006bey-secret","message":"{message_prefix}\u0061cct-secret"}}}}"#
    );
    let capture_context = CompactFailureCaptureContext {
        session_id: tau_proto::SessionId::parse("session-test").expect("session"),
        agent_prompt_id: Some(tau_proto::AgentPromptId::parse("prompt-test").expect("prompt")),
        enabled: true,
        credentials: vec![api_key.to_vec(), account_id.to_vec()],
        sink: None,
        body_chunk_observer: None,
    };
    let mut accumulator = capture_context.body_capture();
    accumulator.push(wire_body.as_bytes());

    let record = captured_record(
        &capture_context,
        400,
        &HeaderMap::new(),
        accumulator.finish(true),
    );
    let parsed = &record["body"]["parsed_error"];
    let original_code = format!("{code_prefix}key-secret");
    let original_message = format!("{message_prefix}acct-secret");
    let redacted_code = format!("{code_prefix}<redacted-credential>");
    let redacted_message = format!("{message_prefix}<redacted-credential>");
    let expected_fields = [
        (
            "code",
            original_code.as_str(),
            redacted_code.as_str(),
            MAX_PARSED_IDENTIFIER_SCALARS,
        ),
        (
            "type",
            "acct-secret type",
            "<redacted-credential> type",
            MAX_PARSED_IDENTIFIER_SCALARS,
        ),
        (
            "param",
            "param key-secret",
            "param <redacted-credential>",
            MAX_PARSED_IDENTIFIER_SCALARS,
        ),
        (
            "message",
            original_message.as_str(),
            redacted_message.as_str(),
            MAX_PARSED_MESSAGE_SCALARS,
        ),
    ];

    for (name, original, redacted, max_scalars) in expected_fields {
        let field = &parsed[name];
        let retained = redacted.chars().take(max_scalars).collect::<String>();
        assert_eq!(field["utf8"], retained);
        let decoded = BASE64_STANDARD
            .decode(field["base64"].as_str().expect("base64"))
            .expect("decode parsed field");
        assert_eq!(decoded, retained.as_bytes());
        assert!(!retained.contains(std::str::from_utf8(api_key).expect("UTF-8 API key")));
        assert!(!retained.contains(std::str::from_utf8(account_id).expect("UTF-8 account ID")));
        assert_eq!(field["original_bytes"], original.len());
        assert_eq!(field["original_unicode_scalars"], original.chars().count());
        assert_eq!(field["retained_bytes"], retained.len());
        assert_eq!(field["retained_unicode_scalars"], retained.chars().count());
        assert_eq!(field["truncated"], retained.len() < redacted.len());
    }
    assert_eq!(parsed["code"]["truncated"], true);
    assert_eq!(parsed["type"]["truncated"], false);
    assert_eq!(parsed["param"]["truncated"], false);
    assert_eq!(parsed["message"]["truncated"], true);
}

/// Crossing the 64-KiB prefix cap must stop retention, hash every byte in the
/// delivered crossing chunk, and state that EOF/full-body coverage is unknown.
#[test]
fn oversized_failure_capture_reports_honest_hash_coverage() {
    let capture = context(true);
    let prefix = vec![b'a'; MAX_UNREDACTED_PREFIX_BYTES];
    let crossing = vec![b'b'; 257];
    let mut accumulator = capture.body_capture();
    accumulator.push(&prefix);
    assert!(!accumulator.reached_retention_limit());
    accumulator.push(&crossing);
    assert!(accumulator.reached_retention_limit());
    let mut delivered = prefix.clone();
    delivered.extend_from_slice(&crossing);

    let record = captured_record(&capture, 413, &HeaderMap::new(), accumulator.finish(false));

    assert_eq!(record["body"]["decoded_bytes_received"], delivered.len());
    assert!(
        record["body"]["retained_bytes"]
            .as_u64()
            .expect("retained bytes")
            <= MAX_RETAINED_BODY_BYTES as u64
    );
    assert_eq!(record["body"]["complete"], false);
    assert_eq!(record["body"]["truncated"], true);
    assert_eq!(record["body"]["sha256_coverage"], "decoded_bytes_received");
    assert_eq!(
        record["body"]["sha256_decoded_received"],
        format!("{:x}", Sha256::digest(&delivered))
    );
    assert!(record["body"].get("parsed_error").is_none());
}

/// Semantic error classification depends on EOF and the inclusive 64-KiB
/// limit, not on capture policy or the forensic credential lookahead.
#[tokio::test]
async fn compact_error_body_classification_has_an_independent_limit() {
    use std::sync::Arc;

    use tau_proto::ProviderFailureKind;
    use tokio::sync::Notify;
    use tungstenite::http::Response;

    use crate::common::LlmError;

    for enabled in [false, true] {
        for credential_len in [21, 36] {
            for len in [65535, 65536, 65537] {
                let mut wire = br#"{"error":{"code":"context_length_exceeded"}}"#.to_vec();
                wire.resize(len, b' ');
                let response = Response::builder()
                    .status(400)
                    .body(wire)
                    .expect("response");
                let cancel = Arc::new(Notify::new());
                let mut capture = context(enabled).with_test_sink(Arc::default());
                capture.credentials = vec![vec![b'x'; credential_len]];
                if 65536 < len {
                    // Another read after the oversize chunk would see
                    // cancellation.
                    let wake = Arc::clone(&cancel);
                    capture =
                        capture.with_test_body_chunk_observer(Arc::new(move || wake.notify_one()));
                }
                let text = crate::responses::read_compact_error_body(
                    response.into(),
                    &capture,
                    &cancel,
                    &mut None,
                )
                .await
                .expect("read error body");
                let expected = if len <= 65536 {
                    ProviderFailureKind::ContextWindowExceeded
                } else {
                    assert!(text.is_empty());
                    ProviderFailureKind::RequestRejected
                };
                assert_eq!(
                    LlmError::HttpStatus(400, text).failure_kind(),
                    Some(expected)
                );
            }
        }
    }
}

/// Debug-disabled prompts must not submit even bounded failure evidence.
#[test]
fn disabled_failure_capture_submits_nothing() {
    let mut submitted = false;
    context(false).submit_with(
        400,
        &HeaderMap::new(),
        BodyCapture::new(MAX_CREDENTIAL_BYTES - 1).finish(true),
        |_| submitted = true,
    );
    assert!(!submitted);
}

/// Header and parsed-message fields must carry exact truncation metadata and
/// never exceed their independent byte ceilings.
#[test]
fn failure_capture_bounds_headers_and_provider_message() {
    let message = "m".repeat(MAX_PARSED_MESSAGE_BYTES + 1);
    let wire_body =
        serde_json::to_vec(&serde_json::json!({"error": {"message": message}})).expect("JSON");
    let mut accumulator = BodyCapture::new(MAX_CREDENTIAL_BYTES - 1);
    accumulator.push(&wire_body);
    let mut headers = HeaderMap::new();
    headers.insert(
        "request-id",
        HeaderValue::from_bytes(&vec![b'r'; MAX_HEADER_BYTES + 1]).expect("header"),
    );

    let record = captured_record(&context(true), 400, &headers, accumulator.finish(true));

    assert_eq!(
        record["http"]["headers"]["request_id"]["retained_bytes"],
        MAX_HEADER_BYTES
    );
    assert_eq!(record["http"]["headers"]["request_id"]["truncated"], true);
    assert_eq!(
        record["body"]["parsed_error"]["message"]["retained_bytes"],
        MAX_PARSED_MESSAGE_SCALARS
    );
    assert_eq!(
        record["body"]["parsed_error"]["message"]["retained_unicode_scalars"],
        MAX_PARSED_MESSAGE_SCALARS
    );
    assert_eq!(record["body"]["parsed_error"]["message"]["truncated"], true);
}

/// A credential split across the 64-KiB evidence boundary must be removed as
/// one secret before the redacted prefix cap is applied.
#[test]
fn credential_crossing_prefix_boundary_is_fully_redacted() {
    let credential = b"credential-value";
    let mut wire_body = vec![b'x'; MAX_UNREDACTED_PREFIX_BYTES - credential.len() / 2];
    let split = credential.len() / 2;
    wire_body.extend_from_slice(&credential[..split]);
    let capture_context = context(true);
    let mut accumulator = capture_context.body_capture();
    accumulator.push(&wire_body);
    accumulator.push(&credential[split..]);
    accumulator.push(b"tail-padding-that-fills-lookahead");

    let record = captured_record(
        &capture_context,
        400,
        &HeaderMap::new(),
        accumulator.finish(false),
    );
    let retained = BASE64_STANDARD
        .decode(
            record["body"]["redacted_decoded_prefix_base64"]
                .as_str()
                .expect("base64"),
        )
        .expect("decode");

    assert!(
        !retained
            .windows(credential.len())
            .any(|window| window == credential)
    );
    assert!(retained.len() <= MAX_RETAINED_BODY_BYTES);
    assert!(
        retained
            .windows(REDACTION.len())
            .any(|window| window == REDACTION)
    );
    assert!(!retained.ends_with(&credential[..split]));
}

/// EOF proves the semantic body complete, but a shorter forensic prefix can
/// end inside a credential or at an overlapping complete match.
#[test]
fn truncated_eof_withholds_credential_fragments() {
    let mut capture = context(true);
    capture.credentials = vec![b"abcab".to_vec()];
    for (suffix, tail) in [("abc", "ab"), ("abcab", "!"), ("abcabc", "ab")] {
        let padding = vec![b'x'; MAX_UNREDACTED_PREFIX_BYTES + 4 - suffix.len()];
        let mut body = capture.body_capture();
        body.push(&padding);
        body.push(suffix.as_bytes());
        body.push(tail.as_bytes());
        let record = captured_record(&capture, 400, &HeaderMap::new(), body.finish(true));
        let retained = BASE64_STANDARD
            .decode(
                record["body"]["redacted_decoded_prefix_base64"]
                    .as_str()
                    .expect("base64"),
            )
            .expect("decode");
        assert_eq!(retained.len(), padding.len());
        assert_eq!(retained, padding);
    }
}

/// An incomplete below-cap body ending in a credential prefix must withhold the
/// ambiguous suffix and mark that private evidence as truncated.
#[test]
fn incomplete_short_body_withholds_credential_prefix() {
    let capture_context = context(true);
    let credential_prefix = b"credential-val";
    let mut accumulator = capture_context.body_capture();
    accumulator.push(b"diagnostic:");
    accumulator.push(credential_prefix);

    let record = captured_record(
        &capture_context,
        400,
        &HeaderMap::new(),
        accumulator.finish(false),
    );
    let retained = BASE64_STANDARD
        .decode(
            record["body"]["redacted_decoded_prefix_base64"]
                .as_str()
                .expect("base64"),
        )
        .expect("decode");

    assert_eq!(retained, b"diagnostic:");
    assert_eq!(record["body"]["truncated"], true);
}

/// Parsed provider fields accept only strings; null, numbers, and containers
/// must not masquerade as bounded diagnostic prose.
#[test]
fn parsed_provider_fields_reject_non_strings() {
    let wire_body = serde_json::to_vec(&serde_json::json!({
        "error": {
            "code": 42,
            "type": null,
            "param": ["input"],
            "message": {"text": "not prose"}
        }
    }))
    .expect("JSON");
    let mut accumulator = BodyCapture::new(MAX_CREDENTIAL_BYTES - 1);
    accumulator.push(&wire_body);

    let record = captured_record(
        &context(true),
        400,
        &HeaderMap::new(),
        accumulator.finish(true),
    );

    assert!(record["body"].get("parsed_error").is_none());
}
