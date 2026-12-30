use std::cell::Cell;
use std::io::Write as _;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, atomic as path_std_sync_atomic};
use std::{
    collections as path_std_collections, io as path_std_io, net as path_std_net,
    sync as path_std_sync,
};

mod cache_diagnostics;
mod scripted_tcp_server;
mod stream_terminal;

use scripted_tcp_server::ScriptedTcpServer;
use tau_proto::ToolResultStatus;
use tau_provider::debug_capture_writer::ProviderDebugCaptureClass;

use super::*;

/// In-memory trace writer for production attempt assertions.
#[derive(Clone, Default)]
struct TraceWriter(Arc<path_std_sync::Mutex<Vec<u8>>>);

impl path_std_io::Write for TraceWriter {
    /// Append formatted trace bytes.
    fn write(&mut self, bytes: &[u8]) -> path_std_io::Result<usize> {
        self.0.lock().expect("trace lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// The in-memory sink has no external buffer.
    fn flush(&mut self) -> path_std_io::Result<()> {
        Ok(())
    }
}

/// A longer profile limit permits local queue/prefill latency without weakening
/// semantic renewal, the absolute cap, or cancellation polling.
#[test]
fn configured_idle_timeout_preserves_semantic_deadline_bounds() {
    let dispatched_at = Instant::now();
    let mut deadlines = RequestDeadlines::new(
        dispatched_at,
        NonZeroU32::new(600).expect("positive idle limit"),
    );
    assert!(!deadlines.expired(dispatched_at + Duration::from_secs(599)));
    assert!(deadlines.expired(dispatched_at + Duration::from_secs(600)));
    assert_eq!(
        deadlines.poll_timeout(dispatched_at + Duration::from_secs(301)),
        Duration::from_secs(1)
    );
    let mut state = StreamState::new();
    state.append_assistant_text_delta("accepted").expect("text");
    state.semantic_progress_at = Some(dispatched_at + Duration::from_secs(599));
    deadlines.observe(&state);
    assert!(!deadlines.expired(dispatched_at + Duration::from_secs(1198)));
    assert!(deadlines.expired(dispatched_at + Duration::from_secs(1199)));

    state.append_reasoning_delta("later").expect("reasoning");
    state.semantic_progress_at = Some(dispatched_at + Duration::from_secs(1799));
    deadlines.observe(&state);
    assert!(deadlines.expired(dispatched_at + STREAM_ABSOLUTE_TIMEOUT));

    TEST_REQUEST_NOW.with(|clock| {
        assert!(
            clock
                .replace(Some(dispatched_at + STREAM_ABSOLUTE_TIMEOUT))
                .is_none()
        );
    });
    let canceled = ensure_request_active(
        &deadlines,
        &mut || true,
        &tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
        "http://localhost/v1/chat/completions",
        tau_provider::OutboundPhase::Body,
    );
    TEST_REQUEST_NOW.with(|clock| clock.set(None));
    assert!(matches!(canceled, Err(LlmError::Canceled)));
}

/// A valid JSON prefix of a truncated body cannot override the HTTP rejection.
#[test]
fn truncated_error_body_preserves_retry_after() {
    let server = ScriptedTcpServer::spawn(|mut socket| {
        let mut request = [0_u8; 16 * 1024];
        let _ = path_std_io::Read::read(&mut socket, &mut request).expect("request");
        socket
            .write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 600\r\n\
                  Content-Length: 100\r\nConnection: close\r\n\r\n\
                  {\"error\":{\"code\":\"context_length_exceeded\"}}",
            )
            .expect("response");
    });
    let mut configured = provider();
    configured.base_url = format!("http://{}/v1", server.address());
    let outcome = run_attempt(
        &prompt(),
        &resolved_provider(&configured),
        &configured.models[0],
        false,
        &mut |_| {},
        &mut || false,
        &tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
    );
    server.finish();
    let AttemptOutcome::Retryable { decision, .. } = outcome else {
        panic!("truncated 429 must retry");
    };
    assert_eq!(decision.class, RetryClass::Throttle);
    assert_eq!(decision.retry_after, Some(Duration::from_secs(600)));
}

/// Production HTTP dispatch honors configured idle seconds while waiting for
/// headers; advancing only the test clock avoids a ten-minute regression test.
#[test]
fn configured_idle_timeout_reaches_http_dispatch() {
    let server = ScriptedTcpServer::spawn(move |mut socket| {
        let mut request = [0_u8; 16 * 1024];
        let _ = path_std_io::Read::read(&mut socket, &mut request).expect("request");
        let events = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ready\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
            events.len()
        )
        .expect("response");
    });
    let mut configured = provider();
    configured.base_url = format!("http://{}/v1", server.address());
    let model = configured.models[0].clone();
    let mut resolved = resolved_provider(&configured);
    resolved.application_idle_timeout_secs = NonZeroU32::new(600).expect("positive");
    let initial_now = Instant::now();
    TEST_REQUEST_NOW.with(|clock| assert!(clock.replace(Some(initial_now)).is_none()));
    let outcome = run_attempt(
        &prompt(),
        &resolved,
        &model,
        false,
        &mut |update| {
            if matches!(update, AttemptUpdate::Dispatched(_)) {
                set_test_request_now(initial_now + Duration::from_secs(599));
            }
        },
        &mut || false,
        &tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
    );
    TEST_REQUEST_NOW.with(|clock| clock.set(None));
    server.finish();
    assert!(
        matches!(outcome, AttemptOutcome::Completed(_)),
        "{outcome:?}"
    );
}

/// Semantic assistant output renews the idle deadline from its accepted time.
#[test]
fn semantic_progress_renews_request_idle_deadline() {
    let dispatched_at = Instant::now();
    let mut deadlines = RequestDeadlines::new(dispatched_at, DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS);
    let mut state = StreamState::new();

    state
        .append_assistant_text_delta("accepted")
        .expect("accept semantic text");
    state.semantic_progress_at = Some(dispatched_at + STREAM_IDLE_TIMEOUT - Duration::from_secs(1));
    deadlines.observe(&state);

    assert!(!deadlines.expired(
        dispatched_at + STREAM_IDLE_TIMEOUT + STREAM_IDLE_TIMEOUT - Duration::from_secs(2)
    ));
    assert!(deadlines.expired(dispatched_at + STREAM_IDLE_TIMEOUT * 2));
}

/// Semantic progress cannot renew the absolute request deadline beyond thirty
/// minutes from dispatch.
#[test]
fn request_absolute_deadline_never_renews() {
    let dispatched_at = Instant::now();
    let mut deadlines = RequestDeadlines::new(dispatched_at, DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS);
    let mut state = StreamState::new();
    state
        .append_reasoning_delta("later")
        .expect("accept semantic reasoning");
    state.semantic_progress_at =
        Some(dispatched_at + STREAM_ABSOLUTE_TIMEOUT - Duration::from_secs(1));
    deadlines.observe(&state);
    assert!(deadlines.expired(dispatched_at + STREAM_ABSOLUTE_TIMEOUT));
}

/// Empty objects, usage, status metadata, identifiers, and empty semantic
/// fields must not turn content-free stream chatter into idle-clock progress.
#[test]
fn content_free_stream_chatter_does_not_renew_request_idle_deadline() {
    let dispatched_at = Instant::now();
    let mut deadlines = RequestDeadlines::new(dispatched_at, DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS);
    let mut state = StreamState::new();
    for event in [
        serde_json::json!({}),
        serde_json::json!({"usage": {"prompt_tokens": 1}}),
        serde_json::json!({"id": "response-id", "status": "in_progress"}),
        serde_json::json!({
            "choices": [{
                "delta": {
                    "content": "",
                    "reasoning_content": "",
                    "tool_calls": [{"index": 0, "id": "call-id", "function": {}}],
                }
            }]
        }),
    ] {
        apply_event(&mut state, &event, &mut |_| {}).expect("content-free event");
        deadlines.observe(&state);
    }

    assert_eq!(state.semantic_progress_generation, 0);
    assert!(deadlines.expired(dispatched_at + STREAM_IDLE_TIMEOUT));
}

/// The ordinary SSE production parser renews the request deadline for accepted
/// tool names and arguments.
#[test]
fn ordinary_stream_semantics_drive_request_idle_progress() {
    let dispatched_at = Instant::now();
    let mut deadlines = RequestDeadlines::new(dispatched_at, DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS);
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(false);
    let event = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
        "\"function\":{\"name\":\"status\",\"arguments\":\"{}\"}}]}}]}\n\n"
    );

    process_stream_chunk(
        event.as_bytes(),
        &mut Vec::new(),
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| {},
    )
    .expect("ordinary semantic event");
    deadlines.observe(&state);
    let accepted_at = state
        .semantic_progress_at
        .expect("semantic acceptance time");

    assert_eq!(state.semantic_progress_generation, 2);
    assert!(!deadlines.expired(accepted_at + STREAM_IDLE_TIMEOUT - Duration::from_millis(1)));
}

/// The standalone local-summary production parser uses the same semantic idle
/// clock while its accepted narrative remains private pending final validation.
#[test]
fn local_summary_stream_semantics_drive_request_idle_progress() {
    let dispatched_at = Instant::now();
    let mut deadlines = RequestDeadlines::new(dispatched_at, DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS);
    let mut state = StreamState::new_for_attempt(
        CacheUsageCompat::None,
        Some(tau_proto::ByteCount::new(1024)),
    );
    let mut raw_events = DebugEventCapture::new(false);
    let event = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"summary\"}}]}\n\n";

    process_stream_chunk(
        event,
        &mut Vec::new(),
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| {},
    )
    .expect("private summary semantic event");
    deadlines.observe(&state);
    let accepted_at = state
        .semantic_progress_at
        .expect("semantic acceptance time");

    assert_eq!(state.semantic_progress_generation, 1);
    assert!(!deadlines.expired(accepted_at + STREAM_IDLE_TIMEOUT - Duration::from_millis(1)));
}

#[derive(Clone, Copy)]
enum NumericStatusExpectation {
    Terminal,
    Retry(RetryClass),
}

fn numeric_status_cases() -> impl Iterator<Item = (u16, NumericStatusExpectation)> {
    (400..500)
        .map(|status| {
            let expected = match status {
                401 | 403 => NumericStatusExpectation::Retry(RetryClass::Auth),
                408 | 425 => NumericStatusExpectation::Retry(RetryClass::Transport),
                429 => NumericStatusExpectation::Retry(RetryClass::Throttle),
                _ => NumericStatusExpectation::Terminal,
            };
            (status, expected)
        })
        .chain([500, 503, 599].into_iter().map(|status| {
            (
                status,
                NumericStatusExpectation::Retry(RetryClass::Overload),
            )
        }))
}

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

/// Cache counters are ignored unless the configured route explicitly declares
/// the matching OpenAI-compatible usage schema. Accepted counters remain
/// ordinary-request observations with unknown expiry confidence, preventing
/// reads or writes from becoming TTL or renewal facts.
#[test]
fn cache_usage_requires_explicit_route_capability() {
    let wire_usage = serde_json::json!({
        "prompt_tokens": 100,
        "completion_tokens": 5,
        "prompt_tokens_details": {
            "cached_tokens": 80,
            "cache_write_tokens": 10
        }
    });
    let mut disabled = StreamState::new();
    capture_usage(&mut disabled, &wire_usage);
    let disabled = disabled.usage().expect("ordinary usage remains available");
    assert_eq!(disabled.prompt_cached_tokens, 0);
    assert_eq!(disabled.cache, None);

    let mut enabled = StreamState::new_with_cache_usage(CacheUsageCompat::OpenAi);
    capture_usage(&mut enabled, &wire_usage);
    let enabled = enabled.usage().expect("explicit cache usage");
    let cache = enabled.cache.expect("normalized cache observations");
    assert_eq!(cache.read_tokens, Some(80));
    assert_eq!(cache.write_tokens, Some(10));
    assert_eq!(cache.avoided_prefill_tokens, Some(80));
    assert_eq!(
        cache.refresh_reason,
        Some(tau_proto::ProviderCacheRefreshReason::OrdinaryRequest)
    );
    assert_eq!(
        cache.expiry_confidence,
        Some(tau_proto::ProviderCacheExpiryConfidence::Unknown)
    );
}

/// An explicitly reported zero cache read remains distinguishable from a
/// missing cache observation on a capable route.
#[test]
fn explicit_zero_cache_usage_remains_present() {
    let mut state = StreamState::new_with_cache_usage(CacheUsageCompat::OpenAi);
    capture_usage(
        &mut state,
        &serde_json::json!({
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "prompt_tokens_details": {"cached_tokens": 0}
        }),
    );

    let cache = state
        .usage()
        .expect("explicit zero usage")
        .cache
        .expect("explicit zero cache observation");
    assert_eq!(cache.read_tokens, Some(0));

    let mut absent = StreamState::new_with_cache_usage(CacheUsageCompat::OpenAi);
    capture_usage(
        &mut absent,
        &serde_json::json!({
            "prompt_tokens": 10,
            "completion_tokens": 1
        }),
    );
    assert_eq!(
        absent.usage().expect("ordinary usage").cache,
        None,
        "a capable route must not invent missing cache observations"
    );
}

/// DeepSeek hit and miss fields use their declared schema and contradictory
/// counters clamp deterministically in read-then-write-then-miss order.
#[test]
fn deepseek_cache_usage_normalizes_contradictory_counters() {
    let mut state = StreamState::new_with_cache_usage(CacheUsageCompat::DeepSeek);
    capture_usage(
        &mut state,
        &serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 0,
            "prompt_cache_hit_tokens": 90,
            "prompt_cache_miss_tokens": 90
        }),
    );

    let usage = state.usage().expect("DeepSeek usage");
    let cache = usage.cache.expect("DeepSeek cache observations");
    assert_eq!(cache.read_tokens, Some(90));
    assert_eq!(cache.miss_tokens, Some(10));
    assert_eq!(
        cache.expiry_confidence,
        Some(tau_proto::ProviderCacheExpiryConfidence::Probabilistic)
    );
    assert_eq!(cache.hit_ratio_millionths(), Some(900_000));
}

/// Replay linked results through native tool messages, preserving web content
/// and wait headers while applying error and cancellation framing.
#[test]
fn native_tool_messages_preserve_result_text_and_status() {
    let success = |text| (ToolResultStatus::Success, text, text);
    let cases = [
        success(
            "<tau_web_content adapter=\"exa\" operation=\"search\" content_trust=\"external\">Title: &lt;claim&gt;</tau_web_content>",
        ),
        success(
            "<tau_web_content adapter=\"exa\" operation=\"search\" content_trust=\"external\">Title: <claim> & &lt;/tau_web_content&gt;</tau_web_content>",
        ),
        success(
            "adapter: exa\noperation: search\ncontent_trust: external\n\nTitle: <claim> & </tau_web_content>\nURL: https://example.com\n\\u{000A}",
        ),
        success("interrupted: partial_tool_output\ncause: call-source"),
        (
            ToolResultStatus::Error {
                message: "failed".to_owned(),
            },
            "body",
            "error: failed\n\nbody",
        ),
        (
            ToolResultStatus::Cancelled {
                reason: "stopped".to_owned(),
            },
            "body",
            "canceled: stopped",
        ),
    ];

    let mut calls = Vec::new();
    let mut results = Vec::new();
    let mut expected = Vec::new();
    for (index, (status, body, content)) in cases.into_iter().enumerate() {
        let id = format!("call-{index}");
        expected.push(serde_json::json!({"role": "tool", "tool_call_id": id, "content": content}));
        let call_id = tau_proto::ToolCallId::new(id);
        calls.push(ContextItem::ToolCall(ToolCallItem {
            call_id: call_id.clone(),
            name: tau_proto::ToolName::new("exec"),
            tool_type: ToolType::Function,
            arguments: tau_proto::json_to_cbor(&serde_json::json!({})),
            raw_arguments_json: None,
            responses_envelope: None,
        }));
        results.push(tau_proto::ToolResultItem {
            call_id,
            tool_type: ToolType::Function,
            status,
            output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Text(
                body.to_owned(),
            )),
            presentation: Default::default(),
            provider_content: Vec::new(),
        });
    }
    let mut replay = prompt();
    replay.context.blocks.extend([
        tau_proto::ContextBlock::AssistantResponse(tau_proto::AssistantResponseBlock {
            provider_response_id: None,
            backend: None,
            output_items: calls,
            usage: None,
        }),
        tau_proto::ContextBlock::ToolResults(tau_proto::ToolResultsBlock { items: results }),
    ]);

    let provider = provider();
    let request = try_build_request(&resolved_provider(&provider), &provider.models[0], &replay)
        .expect("build replay request");
    let wire = serde_json::to_value(request).expect("request JSON");
    let messages = wire["messages"].as_array().expect("messages");
    let tools: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(tools, expected.iter().collect::<Vec<_>>());
}

/// Ensures shared outbound categories retain their intended scheduler cadence
/// at the Chat Completions adapter boundary.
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

fn provider() -> TestProvider {
    TestProvider {
        base_url: "http://localhost:1234/v1".to_owned(),
        api_key: String::new(),
        models: vec![AttemptModel {
            id: ModelName::new("test-model"),
            supports_image_tool_results: false,
            image_limits: None,
        }],
        max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
        extra_body: BTreeMap::new(),
        compat: AttemptCompat {
            json_schema: false,
            scheme_exec_grammar: false,
            stream_options: true,
            parallel_tool_calls: true,
            tool_choice: true,
            prompt_cache: None,
            reasoning_effort: Some(ReasoningEffortWire::OpenAi),
            reasoning_replay: ReasoningReplay::ReasoningContent,
            single_initial_system_message: false,
            max_completion_tokens: true,
            cache_usage: CacheUsageCompat::None,
        },
    }
}

struct TestProvider {
    base_url: String,
    api_key: String,
    models: Vec<AttemptModel>,
    max_output_tokens: u32,
    extra_body: BTreeMap<String, serde_json::Value>,
    compat: AttemptCompat,
}

fn resolved_provider(provider: &TestProvider) -> AttemptConfig {
    AttemptConfig {
        unix_socket: None,
        application_idle_timeout_secs: DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS,
        base_url: provider.base_url.clone(),
        api_key: provider.api_key.clone(),
        max_output_tokens: provider.max_output_tokens,
        local_summary_compaction: None,
        ordinary_image_policy: None,
        extra_body: provider.extra_body.clone(),
        compat: provider.compat,
    }
}
/// Ensures streamed Chat Completions tool-call arguments contribute only
/// content-free bytes to provider-owned response stats.
#[test]
fn stream_state_reports_tool_argument_response_bytes() {
    let mut state = StreamState::new();

    state
        .append_tool_arguments_delta(0, "{\"cmd\":")
        .expect("first argument delta");
    state
        .append_tool_arguments_delta(0, "\"ls\"}")
        .expect("second argument delta");

    assert_eq!(
        state.response_bytes_received(),
        r#"{"cmd":"ls"}"#.len() as u64,
    );
}

/// Ensures truncated SSE data at EOF rejects the attempt after transport bytes
/// have been recorded, rather than treating an incomplete provider event as a
/// successful response.
#[test]
fn chat_stream_body_rejects_incomplete_data_at_eof() {
    let bytes = b"data: {\"choices\"";
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(true);
    let mut observed = Vec::new();

    let error = read_chat_stream_body(
        path_std_io::Cursor::new(bytes),
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |state| observed.push(state.response_bytes_received()),
        &mut || false,
    )
    .expect_err("incomplete SSE data must reject the stream");

    assert_eq!(observed, vec![bytes.len() as u64]);
    assert!(raw_events.events().is_empty());
    assert!(matches!(error, LlmError::Json(_)));
}

struct DoneThenPanicReader {
    sent_done: bool,
}

impl std::io::Read for DoneThenPanicReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.sent_done {
            panic!("reader must not be polled again after data: [DONE]");
        }
        self.sent_done = true;
        let bytes = b"data: [DONE]\n\n";
        buf[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    }
}

/// Ensures `[DONE]` terminates the parser without waiting for EOF from a
/// provider that leaves the HTTP body open.
#[test]
fn chat_stream_body_stops_after_done_without_waiting_for_eof() {
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(true);
    let mut updates = 0;

    read_chat_stream_body(
        DoneThenPanicReader { sent_done: false },
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| updates += 1,
        &mut || false,
    )
    .expect("done stream read");

    assert_eq!(updates, 1);
    assert_eq!(
        state.response_bytes_received(),
        b"data: [DONE]\n\n".len() as u64
    );
    assert!(raw_events.events().is_empty());
}

/// Ensures active Chat Completions stream cancellation closes the attempt
/// before any additional provider bytes can become durable output.
#[test]
fn chat_stream_body_observes_prompt_cancellation() {
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(true);
    let error = read_chat_stream_body(
        path_std_io::Cursor::new(b"data: never read\n\n"),
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| {},
        &mut || true,
    )
    .expect_err("canceled stream must stop");
    assert!(matches!(error, LlmError::Canceled));
    assert!(state.output_items.is_empty());
}

/// Runs a real reqwest attempt against a local peer that deliberately stalls
/// either before response headers or after successful SSE headers.
fn assert_reqwest_stall_is_canceled(after_headers: bool) {
    let listener =
        path_std_net::TcpListener::bind(("127.0.0.1", 0)).expect("bind cancellation server");
    let address = listener.local_addr().expect("cancellation server address");
    let (accepted_tx, accepted_rx) = path_std_sync::mpsc::sync_channel(1);
    let (dropped_tx, dropped_rx) = path_std_sync::mpsc::sync_channel(1);
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept cancellation request");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set server read timeout");
        let mut request = [0_u8; 8192];
        let read = stream.read(&mut request).expect("read request bytes");
        assert!(read > 0, "client must send a request before cancellation");
        if after_headers {
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                      transfer-encoding: chunked\r\n\r\n",
                )
                .expect("write stalled response headers");
            stream.flush().expect("flush stalled response headers");
        }
        accepted_tx.send(()).expect("report accepted request");
        loop {
            match stream.read(&mut request) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    break;
                }
                Err(error) => panic!("client connection was not dropped promptly: {error}"),
            }
        }
        dropped_tx.send(()).expect("report dropped connection");
    });

    let canceled = path_std_sync::Arc::new(path_std_sync_atomic::AtomicBool::new(false));
    let attempt_canceled = path_std_sync::Arc::clone(&canceled);
    let (result_tx, result_rx) = path_std_sync::mpsc::sync_channel(1);
    let attempt = std::thread::spawn(move || {
        let mut configured = provider();
        configured.base_url = format!("http://{address}/v1");
        let model = configured.models[0].clone();
        let prompt = prompt();
        let mut resolved = resolved_provider(&configured);
        resolved.application_idle_timeout_secs = NonZeroU32::new(600).expect("positive");
        let outcome = run_attempt_numbered(
            tau_proto::ProviderAttempt::new(3).expect("attempt"),
            &prompt,
            &resolved,
            &model,
            false,
            &mut |_| {},
            &mut || attempt_canceled.load(path_std_sync_atomic::Ordering::SeqCst),
            &tau_provider::OutboundNetworkPolicy::from_environment(
                path_std_collections::BTreeMap::new(),
                None,
            ),
        );
        result_tx.send(outcome).expect("report attempt outcome");
    });
    accepted_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("reqwest request did not reach local peer");
    canceled.store(true, path_std_sync_atomic::Ordering::SeqCst);
    let AttemptOutcome::Canceled { facts, .. } = result_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("canceled reqwest attempt stayed blocked")
    else {
        panic!("active cancellation must close the finite attempt");
    };
    assert_eq!(
        facts.provider_attempt,
        tau_proto::ProviderAttempt::new(3).expect("attempt")
    );
    assert!(facts.backend_reached);
    assert_eq!(facts.wire_dispatches, 1);
    dropped_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("canceled reqwest future retained its TCP connection");
    attempt.join().expect("attempt thread");
    server.join().expect("server thread");
}

/// Cancellation while awaiting HTTP headers drops the reqwest future/socket.
#[test]
fn reqwest_awaiting_headers_is_prompt_cancelable() {
    assert_reqwest_stall_is_canceled(false);
}

/// Cancellation while a successful SSE body is stalled drops future/socket.
#[test]
fn reqwest_stalled_success_body_is_prompt_cancelable() {
    assert_reqwest_stall_is_canceled(true);
}

/// Verify any later stream outcome loses to an expired deadline after accepted
/// progress.
fn assert_callback_crossing_idle_yields_deadline(events: &str) {
    let events = events.to_owned();
    let server = ScriptedTcpServer::spawn(move |mut socket| {
        let mut request = [0_u8; 16 * 1024];
        let _ = path_std_io::Read::read(&mut socket, &mut request).expect("read request");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{events}",
            events.len()
        );
        socket
            .write_all(response.as_bytes())
            .expect("write streamed response");
    });
    let mut configured = provider();
    configured.base_url = format!("http://{}/v1", server.address());
    let model = configured.models[0].clone();
    let resolved = resolved_provider(&configured);
    let initial_now = Instant::now();
    let outcome = with_test_request_deadline_limits(
        Duration::from_millis(20),
        Duration::from_secs(1),
        initial_now,
        || {
            run_attempt(
                &prompt(),
                &resolved,
                &model,
                false,
                &mut |update| {
                    if matches!(
                        update,
                        AttemptUpdate::Progress(progress) if progress.has_timed_semantic_output()
                    ) {
                        set_test_request_now(initial_now + Duration::from_millis(40));
                    }
                },
                &mut || false,
                &tau_provider::OutboundNetworkPolicy::from_environment(
                    path_std_collections::BTreeMap::new(),
                    None,
                ),
            )
        },
    );
    server.finish();

    let AttemptOutcome::Retryable {
        decision, progress, ..
    } = outcome
    else {
        panic!("expired semantic stream must remain retryable");
    };
    assert_eq!(decision.class, RetryClass::Transport);
    assert_eq!(progress, SemanticProgress::Parsed);
}

/// Complete SSE lines recheck the deadline after callbacks before returning a
/// later parser error from the same provider event.
#[test]
fn production_chunk_parser_error_rechecks_deadline_after_callback() {
    assert_callback_crossing_idle_yields_deadline(
        "data: {\"choices\":[{\"delta\":{\"content\":\"accepted\"},\
         \"finish_reason\":\"unsupported\"}]}\n\n",
    );
}

/// An incomplete final SSE line parsed at EOF rechecks the deadline after
/// callbacks before returning its later parser error.
#[test]
fn production_eof_parser_error_rechecks_deadline_after_callback() {
    assert_callback_crossing_idle_yields_deadline(
        "data: {\"choices\":[{\"delta\":{\"content\":\"accepted\"},\
         \"finish_reason\":\"unsupported\"}]}",
    );
}

/// A ready `[DONE]` terminal cannot bypass the deadline crossed by a semantic
/// progress callback.
#[test]
fn production_ready_terminal_rechecks_deadline_after_callback() {
    assert_callback_crossing_idle_yields_deadline(
        "data: {\"choices\":[{\"delta\":{\"content\":\"accepted\"}}]}\n\n\
         data: [DONE]\n\n",
    );
}

/// A later semantic event in the same decoded chunk cannot renew an idle
/// deadline already crossed by an earlier semantic callback.
#[test]
fn production_same_chunk_semantics_cannot_revive_expired_idle_deadline() {
    assert_callback_crossing_idle_yields_deadline(
        "data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n\
         data: {\"choices\":[{\"delta\":{\"content\":\"second\"}}]}\n\n\
         data: [DONE]\n\n",
    );
}

/// Ensures transport failures crossing the Chat Completions attempt facade
/// expose only closed retry facts, never target/proxy credentials or endpoints.
#[test]
fn attempt_transport_failure_redacts_backend_canaries() {
    let proxy = ScriptedTcpServer::spawn(|socket| {
        drop(socket);
    });
    let address = proxy.address();
    let mut configured = provider();
    configured.base_url = "http://target-backend-canary.invalid/v1".to_owned();
    configured.api_key = "bearer-backend-canary".to_owned();
    let model = configured.models[0].clone();
    let prompt = prompt();
    let resolved = resolved_provider(&configured);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(
        path_std_collections::BTreeMap::from([(
            "http_proxy".to_owned(),
            format!("http://proxy-user-canary:proxy-pass-canary@{address}"),
        )]),
        None,
    );
    let trace_output = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .without_time()
        .with_ansi(false)
        .with_writer({
            let trace_output = trace_output.clone();
            move || trace_output.clone()
        })
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || {
        run_attempt(
            &prompt,
            &resolved,
            &model,
            false,
            &mut |_| {},
            &mut || false,
            &network,
        )
    });
    proxy.finish();
    assert!(matches!(outcome, AttemptOutcome::Retryable { .. }));
    let trace =
        String::from_utf8(trace_output.0.lock().expect("trace lock").clone()).expect("UTF-8 trace");
    assert!(trace.contains("outcome=\"retryable\""), "{trace}");
    assert!(trace.contains("dispatch_count=1"), "{trace}");
    let projection = format!("{outcome:?}");
    for canary in [
        "target-backend-canary",
        "bearer-backend-canary",
        "proxy-user-canary",
        "proxy-pass-canary",
        &address.to_string(),
    ] {
        assert!(
            !projection.contains(canary),
            "leaked {canary}: {projection}"
        );
    }
}

/// A finite attempt reports exactly one dispatch observation before the backend
/// can accept its first request bytes.
#[test]
fn attempt_dispatch_precedes_backend_send_and_occurs_once() {
    let dispatched = path_std_sync::Arc::new(path_std_sync_atomic::AtomicBool::new(false));
    let server_observation = path_std_sync::Arc::clone(&dispatched);
    let server = ScriptedTcpServer::spawn(move |mut socket| {
        assert!(server_observation.load(std::sync::atomic::Ordering::SeqCst));
        let mut request = [0_u8; 4096];
        let bytes_read = path_std_io::Read::read(&mut socket, &mut request).expect("read request");
        assert!(0 < bytes_read);
    });
    let mut configured = provider();
    configured.base_url = format!("http://{}/v1", server.address());
    let model = configured.models[0].clone();
    let resolved = resolved_provider(&configured);
    let mut dispatch_count = 0;
    let provider_attempt = tau_proto::ProviderAttempt::new(3).expect("attempt");
    let outcome = run_attempt_numbered(
        provider_attempt,
        &prompt(),
        &resolved,
        &model,
        false,
        &mut |update| {
            if matches!(update, AttemptUpdate::Dispatched(_)) {
                dispatch_count += 1;
                dispatched.store(true, path_std_sync_atomic::Ordering::SeqCst);
            }
        },
        &mut || false,
        &tau_provider::OutboundNetworkPolicy::from_environment(
            path_std_collections::BTreeMap::new(),
            None,
        ),
    );
    server.finish();
    assert_eq!(dispatch_count, 1);
    let AttemptOutcome::Retryable { facts, .. } = outcome else {
        panic!("closed peer must produce a retryable transport failure");
    };
    assert_eq!(facts.provider_attempt, provider_attempt);
    assert_eq!(facts.wire_dispatches, 1);
    assert!(facts.backend_reached);
}

/// Cancellation that becomes visible immediately before request dispatch must
/// not publish or capture a backend transition that never reached its first
/// send-future poll.
#[test]
fn pre_dispatch_cancellation_produces_no_dispatch_observations() {
    TEST_DEBUG_CAPTURES.with(|captures| *captures.borrow_mut() = Some(Vec::new()));
    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("bind backend sentinel");
    listener
        .set_nonblocking(true)
        .expect("set backend sentinel nonblocking");
    let mut configured = provider();
    configured.base_url = format!(
        "http://{}/v1",
        listener.local_addr().expect("sentinel address")
    );
    let model = configured.models[0].clone();
    let resolved = resolved_provider(&configured);
    let trace_output = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .without_time()
        .with_ansi(false)
        .with_writer({
            let trace_output = trace_output.clone();
            move || trace_output.clone()
        })
        .finish();
    let cancellation_checks = Cell::new(0_u32);
    let mut updates = Vec::new();
    let outcome = tracing::subscriber::with_default(subscriber, || {
        run_attempt(
            &prompt(),
            &resolved,
            &model,
            true,
            &mut |update| updates.push(matches!(update, AttemptUpdate::Dispatched(_))),
            &mut || {
                let check = cancellation_checks.get() + 1;
                cancellation_checks.set(check);
                check == 2
            },
            &tau_provider::OutboundNetworkPolicy::from_environment(
                path_std_collections::BTreeMap::new(),
                None,
            ),
        )
    });

    let AttemptOutcome::Canceled { facts, progress } = outcome else {
        panic!("pre-dispatch cancellation must remain canceled");
    };
    assert_eq!(progress, SemanticProgress::None);
    assert_eq!(facts.wire_dispatches, 0);
    assert!(!facts.backend_reached);
    assert_eq!(cancellation_checks.get(), 2);
    assert!(updates.is_empty());
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == path_std_io::ErrorKind::WouldBlock
    ));
    let captures = TEST_DEBUG_CAPTURES.with(|captures| {
        captures
            .borrow_mut()
            .take()
            .expect("test capture sink installed")
    });
    assert_eq!(captures.len(), 1);
    assert_eq!(
        captures[0].class(),
        ProviderDebugCaptureClass::ProviderAttemptTiming
    );
    let trace =
        String::from_utf8(trace_output.0.lock().expect("trace lock").clone()).expect("UTF-8 trace");
    assert!(trace.contains("outcome=\"canceled\""), "{trace}");
    assert!(trace.contains("dispatch_count=0"), "{trace}");
}

/// Local route resolution failures retain the real logical attempt but report
/// that no backend request crossed egress.
#[test]
fn pre_egress_failure_reports_backend_absence() {
    let mut configured = provider();
    configured.base_url = "not a URL".to_owned();
    let model = configured.models[0].clone();
    let provider_attempt = tau_proto::ProviderAttempt::new(4).expect("attempt");
    let outcome = run_attempt_numbered(
        provider_attempt,
        &prompt(),
        &resolved_provider(&configured),
        &model,
        false,
        &mut |_| {},
        &mut || false,
        &tau_provider::OutboundNetworkPolicy::from_environment(
            path_std_collections::BTreeMap::new(),
            None,
        ),
    );
    let AttemptOutcome::Retryable { facts, .. } = outcome else {
        panic!("invalid local route must return a retryable auth-class failure");
    };
    assert_eq!(facts.provider_attempt, provider_attempt);
    assert_eq!(facts.wire_dispatches, 0);
    assert!(!facts.backend_reached);
}

/// The real attempt path submits no pre-egress captures, then exactly one
/// request and one final HTTP-error capture after dispatch with matching
/// logical/wire correlation.
#[test]
fn attempt_path_finalizes_correlated_http_capture_once() {
    TEST_DEBUG_CAPTURES.with(|captures| *captures.borrow_mut() = Some(Vec::new()));
    let mut configured = provider();
    configured.base_url = "not a URL".to_owned();
    let model = configured.models[0].clone();
    let prompt = prompt();
    let attempt = tau_proto::ProviderAttempt::new(7).expect("attempt");
    let network = tau_provider::OutboundNetworkPolicy::from_environment(
        path_std_collections::BTreeMap::new(),
        None,
    );
    let _ = run_attempt_numbered(
        attempt,
        &prompt,
        &resolved_provider(&configured),
        &model,
        true,
        &mut |_| {},
        &mut || false,
        &network,
    );
    assert!(TEST_DEBUG_CAPTURES.with(|captures| {
        captures
            .borrow()
            .as_ref()
            .expect("test capture sink installed")
            .iter()
            .all(|capture| capture.class() == ProviderDebugCaptureClass::ProviderAttemptTiming)
    }));

    let server = ScriptedTcpServer::spawn(|mut socket| {
        let mut request = [0_u8; 4096];
        let _ = path_std_io::Read::read(&mut socket, &mut request).expect("read request");
        path_std_io::Write::write_all(
            &mut socket,
            b"HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: 31\r\nconnection: close\r\n\r\n{\"error\":{\"code\":\"rate_limit\"}}",
        )
        .expect("write response");
    });
    configured.base_url = format!("http://{}/v1", server.address());
    let _ = run_attempt_numbered(
        attempt,
        &prompt,
        &resolved_provider(&configured),
        &model,
        true,
        &mut |_| {},
        &mut || false,
        &network,
    );
    server.finish();
    let captures = TEST_DEBUG_CAPTURES.with(|captures| {
        captures
            .borrow_mut()
            .take()
            .expect("test capture sink installed")
    });
    let timing_count = captures
        .iter()
        .filter(|capture| capture.class() == ProviderDebugCaptureClass::ProviderAttemptTiming)
        .count();
    assert_eq!(timing_count, 2);
    let metadata = captures
        .iter()
        .filter(|capture| capture.class() != ProviderDebugCaptureClass::ProviderAttemptTiming)
        .map(|capture| {
            serde_json::from_slice::<serde_json::Value>(capture.json()).expect("capture JSON")
        })
        .collect::<Vec<_>>();
    assert!(
        metadata.iter().all(|capture| {
            capture["logical_attempt"] == 7 && capture["wire_dispatch_index"] == 1
        })
    );
    assert_eq!(
        metadata
            .iter()
            .filter(|capture| capture.get("http_status") == Some(&serde_json::json!(429)))
            .count(),
        1
    );
}

/// The real HTTP/SSE path must continue semantic processing after raw-event
/// capture crosses 16 MiB while omitting only the ineligible response capture.
#[test]
fn attempt_path_continues_after_raw_event_capture_becomes_ineligible() {
    TEST_DEBUG_CAPTURES.with(|captures| *captures.borrow_mut() = Some(Vec::new()));
    let mut events = over_bound_sse_events();
    events.push_str(
        "data: {\"choices\":[{\"delta\":{\"content\":\"kept\"},\"finish_reason\":\"stop\"}]}\n\n",
    );
    events.push_str("data: [DONE]\n\n");
    let server = spawn_sse_server(events);
    let mut configured = provider();
    configured.base_url = format!("http://{}/v1", server.address());
    let model = configured.models[0].clone();
    let prompt = prompt();
    let outcome = run_attempt(
        &prompt,
        &resolved_provider(&configured),
        &model,
        true,
        &mut |_| {},
        &mut || false,
        &tau_provider::OutboundNetworkPolicy::from_environment(
            path_std_collections::BTreeMap::new(),
            None,
        ),
    );
    server.finish();

    let AttemptOutcome::Completed(success) = outcome else {
        panic!("capture ineligibility must not alter provider success");
    };
    assert_eq!(success.output_items, vec![assistant_text_item("kept")]);
    let captures = TEST_DEBUG_CAPTURES.with(|captures| {
        captures
            .borrow_mut()
            .take()
            .expect("test capture sink installed")
    });
    assert_eq!(captures.len(), 2);
    assert_eq!(
        captures
            .iter()
            .filter(|capture| capture.class() == ProviderDebugCaptureClass::HttpSseRequest)
            .count(),
        1
    );
    assert_eq!(
        captures
            .iter()
            .filter(|capture| capture.class() == ProviderDebugCaptureClass::ProviderAttemptTiming)
            .count(),
        1
    );
}

/// Build individually line-bounded provider events whose retained compact JSON
/// array exceeds the shared 16-MiB raw-message bound.
fn over_bound_sse_events() -> String {
    let padding = "x".repeat(990_000);
    let mut events = String::new();
    for _ in 0..17 {
        events.push_str("data: {\"padding\":\"");
        events.push_str(&padding);
        events.push_str("\"}\n\n");
    }
    events
}

/// Serve one complete finite SSE response through the real reqwest transport.
fn spawn_sse_server(events: String) -> ScriptedTcpServer<()> {
    ScriptedTcpServer::spawn(move |mut socket| {
        let mut request = [0_u8; 16 * 1024];
        let _ = path_std_io::Read::read(&mut socket, &mut request).expect("read request");
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            events.len()
        );
        socket
            .write_all(headers.as_bytes())
            .expect("write response headers");
        socket
            .write_all(events.as_bytes())
            .expect("write streamed response");
    })
}

/// Cancellation and retryable failure after an over-bound transition keep
/// their existing outcomes, submit no response capture, and do not poison a
/// fresh below-bound retry accumulator.
#[test]
fn raw_event_capture_ineligibility_is_isolated_across_cancel_and_retry() {
    TEST_DEBUG_CAPTURES.with(|captures| *captures.borrow_mut() = Some(Vec::new()));
    let trace_output = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer({
            let trace_output = trace_output.clone();
            move || trace_output.clone()
        })
        .finish();
    let prompt = prompt();
    let mut configured = provider();
    let model = configured.models[0].clone();
    let network = tau_provider::OutboundNetworkPolicy::from_environment(
        path_std_collections::BTreeMap::new(),
        None,
    );

    let mut canceled_events = over_bound_sse_events();
    canceled_events.push_str(
        "data: {\"choices\":[{\"delta\":{\"content\":\"cancel-me\"}}]}\n\n\
         data: [DONE]\n\n",
    );
    let cancel_server = spawn_sse_server(canceled_events);
    configured.base_url = format!("http://{}/v1", cancel_server.address());
    let canceled = Cell::new(false);
    let cancel_outcome = tracing::subscriber::with_default(subscriber, || {
        run_attempt_numbered(
            tau_proto::ProviderAttempt::ONE,
            &prompt,
            &resolved_provider(&configured),
            &model,
            true,
            &mut |update| {
                if matches!(
                    update,
                    AttemptUpdate::Progress(progress)
                        if progress.has_timed_semantic_output()
                ) {
                    canceled.set(true);
                }
            },
            &mut || canceled.get(),
            &network,
        )
    });
    cancel_server.finish();
    assert!(matches!(cancel_outcome, AttemptOutcome::Canceled { .. }));

    let mut failed_events = over_bound_sse_events();
    failed_events.push_str("data: {malformed-json}\n\n");
    let failure_server = spawn_sse_server(failed_events);
    configured.base_url = format!("http://{}/v1", failure_server.address());
    let failure_outcome = tracing::subscriber::with_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer({
                let trace_output = trace_output.clone();
                move || trace_output.clone()
            })
            .finish(),
        || {
            run_attempt_numbered(
                tau_proto::ProviderAttempt::new(2).expect("second attempt"),
                &prompt,
                &resolved_provider(&configured),
                &model,
                true,
                &mut |_| {},
                &mut || false,
                &network,
            )
        },
    );
    failure_server.finish();
    assert!(matches!(failure_outcome, AttemptOutcome::Retryable { .. }));

    let fresh_events = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"fresh\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    )
    .to_owned();
    let fresh_server = spawn_sse_server(fresh_events);
    configured.base_url = format!("http://{}/v1", fresh_server.address());
    let fresh_outcome = run_attempt_numbered(
        tau_proto::ProviderAttempt::new(3).expect("third attempt"),
        &prompt,
        &resolved_provider(&configured),
        &model,
        true,
        &mut |_| {},
        &mut || false,
        &network,
    );
    fresh_server.finish();
    assert!(matches!(fresh_outcome, AttemptOutcome::Completed(_)));

    let trace =
        String::from_utf8(trace_output.0.lock().expect("trace lock").clone()).expect("UTF-8 trace");
    assert_eq!(
        trace
            .matches("chat completions response debug capture is ineligible")
            .count(),
        2,
        "{trace}"
    );
    let captures = TEST_DEBUG_CAPTURES.with(|captures| {
        captures
            .borrow_mut()
            .take()
            .expect("test capture sink installed")
    });
    assert_eq!(
        captures
            .iter()
            .filter(|capture| capture.class() != ProviderDebugCaptureClass::ProviderAttemptTiming)
            .map(|capture| capture.class())
            .collect::<Vec<_>>(),
        vec![
            ProviderDebugCaptureClass::HttpSseRequest,
            ProviderDebugCaptureClass::HttpSseRequest,
            ProviderDebugCaptureClass::HttpSseRequest,
            ProviderDebugCaptureClass::HttpSseResponse,
        ]
    );
    let attempts = captures
        .iter()
        .filter(|capture| capture.class() != ProviderDebugCaptureClass::ProviderAttemptTiming)
        .map(|capture| {
            serde_json::from_slice::<serde_json::Value>(capture.json())
                .expect("capture JSON")["logical_attempt"]
                .as_u64()
                .expect("numeric logical attempt")
        })
        .collect::<Vec<_>>();
    assert_eq!(attempts, vec![1, 2, 3, 3]);
}

/// First-output timing uses accepted semantic state rather than replay-safety
/// progress, raw delimiters, ids, or empty structures.
#[test]
fn timed_semantic_output_predicate_matches_chat_contract() {
    let mut state = StreamState::new();
    state.record_transport_response_bytes(10);
    state.pending_content.push_str("<think>");
    state.tool_call_at_mut(0).id.push_str("call-only");
    assert!(!state.has_timed_semantic_output());

    state.tool_call_at_mut(0).name.push_str("lookup");
    assert!(state.has_timed_semantic_output());

    let mut arguments = StreamState::new();
    arguments
        .append_tool_arguments_delta(0, "{\"q\":")
        .expect("accepted arguments");
    assert!(arguments.has_timed_semantic_output());

    let mut text = StreamState::new();
    text.append_assistant_text_delta("hello")
        .expect("accepted assistant text");
    assert!(text.has_timed_semantic_output());

    let mut reasoning = StreamState::new();
    reasoning
        .append_reasoning_delta("why")
        .expect("accepted reasoning text");
    assert!(reasoning.has_timed_semantic_output());
}

/// Ensures a malicious provider cannot grow the pending SSE-line buffer
/// without bound by streaming bytes forever without a newline.
#[test]
fn chat_stream_body_rejects_oversized_partial_line() {
    let bytes = vec![b'x'; MAX_SSE_LINE_BYTES + 1];
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(true);
    let error = read_chat_stream_body(
        path_std_io::Cursor::new(bytes),
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| {},
        &mut || false,
    )
    .expect_err("oversized SSE line must be bounded");
    assert!(matches!(
        error,
        LlmError::Io(error) if error.kind() == std::io::ErrorKind::InvalidData
    ));
}

/// Ensures the SSE line limit excludes complete CRLF framing and accepts
/// content at the exact existing byte boundary.
#[test]
fn complete_sse_line_accepts_exact_byte_limit() {
    let mut pending = vec![b'x'; MAX_SSE_LINE_BYTES];
    pending.extend_from_slice(b"\r\n");

    let complete =
        take_complete_sse_lines(&mut pending).expect("exact-limit complete line must be accepted");

    assert_eq!(complete.len(), MAX_SSE_LINE_BYTES + 2);
    assert!(pending.is_empty());
}

/// Ensures CRLF-terminating an oversized pending line cannot bypass the
/// existing SSE line limit by moving those bytes into the complete prefix.
#[test]
fn complete_sse_line_rejects_byte_over_limit() {
    let mut pending = vec![b'x'; MAX_SSE_LINE_BYTES + 1];
    pending.extend_from_slice(b"\r\n");

    let error = take_complete_sse_lines(&mut pending)
        .expect_err("oversized complete line must be rejected");

    assert!(matches!(
        error,
        LlmError::Io(error) if error.kind() == std::io::ErrorKind::InvalidData
    ));
}

/// Ensures every line in a multi-line complete prefix is checked rather than
/// only the final incomplete suffix after the last newline.
#[test]
fn complete_sse_lines_reject_oversized_nonfinal_line() {
    let mut pending = b"data: {}\n".to_vec();
    pending.extend(std::iter::repeat_n(b'x', MAX_SSE_LINE_BYTES + 1));
    pending.extend_from_slice(b"\ndata: {}\npartial");

    let error = take_complete_sse_lines(&mut pending)
        .expect_err("oversized line inside complete prefix must be rejected");

    assert!(matches!(
        error,
        LlmError::Io(error) if error.kind() == std::io::ErrorKind::InvalidData
    ));
}

/// Ensures one decoded HTTP chunk may contain more than one MiB of complete,
/// individually bounded SSE lines without tripping the residual-line bound.
#[test]
fn chat_stream_chunk_accepts_many_complete_sub_limit_lines() {
    let line = format!("data: {{\"padding\":\"{}\"}}\n", "x".repeat(1024));
    assert!(line.len() < MAX_SSE_LINE_BYTES);
    let line_count = MAX_SSE_LINE_BYTES / line.len() + 1;
    let bytes = line.repeat(line_count);
    assert!(MAX_SSE_LINE_BYTES < bytes.len());

    let mut pending = Vec::new();
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(true);
    let outcome = process_stream_chunk(
        bytes.as_bytes(),
        &mut pending,
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| {},
    )
    .expect("complete sub-limit SSE lines must not exhaust the residual-line bound");

    assert!(!outcome.done);
    assert!(outcome.provider_event);
    assert!(pending.is_empty());
    assert_eq!(raw_events.events().len(), line_count);
}

/// Ensures debug event retention is bounded even when an upstream emits many
/// syntactically valid SSE events before completion.
#[test]
fn chat_stream_body_bounds_debug_event_retention() {
    let mut bytes = Vec::new();
    for _ in 0..(MAX_DEBUG_EVENTS + 10) {
        bytes.extend_from_slice(b"data: {}\n");
    }
    bytes.extend_from_slice(b"data: [DONE]\n");
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(true);
    read_chat_stream_body(
        path_std_io::Cursor::new(bytes),
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| {},
        &mut || false,
    )
    .expect("bounded event stream");
    assert_eq!(raw_events.events().len(), MAX_DEBUG_EVENTS);
}

/// The borrowed compact serializer must count exactly the same array bytes as
/// serde_json across framing, escaping, nesting, and multibyte UTF-8.
#[test]
fn debug_event_capture_compact_byte_count_matches_serde_json() {
    let prompt = prompt();
    let mut capture = DebugEventCapture::new(true);
    let mut expected = Vec::new();
    assert!(matches!(
        capture,
        DebugEventCapture::Eligible {
            compact_array_bytes: 2,
            ..
        }
    ));
    for event in [
        serde_json::json!(null),
        serde_json::json!({"nested": [true, 42, {"escaped": "\"\\\n\u{0001}"}]}),
        serde_json::json!("snow 雪 and lambda λ"),
    ] {
        capture.record(&event, &prompt.agent_prompt_id);
        expected.push(event);
        let expected_bytes = serde_json::to_vec(&expected)
            .expect("JSON values serialize")
            .len() as u64;
        assert!(matches!(
            capture,
            DebugEventCapture::Eligible {
                compact_array_bytes,
                ..
            } if compact_array_bytes == expected_bytes
        ));
    }
}

/// Equality with the shared 16-MiB raw bound remains eligible, while the first
/// proven byte beyond it transitions before cloning the candidate.
#[test]
fn debug_event_capture_accepts_exact_raw_bound_and_rejects_plus_one() {
    let prompt = prompt();
    let exact_event =
        serde_json::Value::String("x".repeat(MAX_DEBUG_RAW_EVENT_ARRAY_BYTES as usize - 4));
    let mut exact = DebugEventCapture::new(true);
    exact.record(&exact_event, &prompt.agent_prompt_id);
    assert!(matches!(
        exact,
        DebugEventCapture::Eligible {
            ref events,
            compact_array_bytes: MAX_DEBUG_RAW_EVENT_ARRAY_BYTES,
        } if events == std::slice::from_ref(&exact_event)
    ));

    let over_event =
        serde_json::Value::String("x".repeat(MAX_DEBUG_RAW_EVENT_ARRAY_BYTES as usize - 3));
    let mut over = DebugEventCapture::new(true);
    over.record(&over_event, &prompt.agent_prompt_id);
    assert!(matches!(over, DebugEventCapture::IneligibleOverRawBound));
}

/// Crossing the raw bound drops retained sensitive values atomically, emits one
/// content-free warning, and makes every suffix record inert.
#[test]
fn debug_event_capture_over_bound_release_warning_and_suffix_are_exact() {
    let prompt = prompt();
    let trace_output = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer({
            let trace_output = trace_output.clone();
            move || trace_output.clone()
        })
        .finish();
    let mut capture = DebugEventCapture::new(true);
    tracing::subscriber::with_default(subscriber, || {
        capture.record(
            &serde_json::json!({"sensitive-canary": "provider-content-canary"}),
            &prompt.agent_prompt_id,
        );
        capture.record(
            &serde_json::Value::String("x".repeat(MAX_DEBUG_RAW_EVENT_ARRAY_BYTES as usize)),
            &prompt.agent_prompt_id,
        );
        capture.record(
            &serde_json::json!({"suffix-canary": "must-be-inert"}),
            &prompt.agent_prompt_id,
        );
    });
    assert!(matches!(capture, DebugEventCapture::IneligibleOverRawBound));
    let trace =
        String::from_utf8(trace_output.0.lock().expect("trace lock").clone()).expect("UTF-8 trace");
    let message = "chat completions response debug capture is ineligible: compact raw-event JSON alone exceeds the protocol bound; skipping capture";
    assert_eq!(trace.matches(message).count(), 1, "{trace}");
    assert!(trace.contains("provider-chat-completions"), "{trace}");
    assert!(trace.contains("agent_prompt_id=ap-test"), "{trace}");
    assert!(
        trace.contains("raw_events_compact_json_bytes_lower_bound=16777217"),
        "{trace}"
    );
    for forbidden in [
        "sensitive-canary",
        "provider-content-canary",
        "suffix-canary",
        "must-be-inert",
        "session-test",
        "test-model",
        "endpoint",
        "error=",
    ] {
        assert!(!trace.contains(forbidden), "leaked {forbidden}: {trace}");
    }
}

/// The established 4,096-event prefix wins before byte accounting, so an
/// oversized suffix cannot invalidate the already complete count-capped
/// capture.
#[test]
fn debug_event_capture_count_cap_precedes_raw_byte_accounting() {
    let prompt = prompt();
    let mut capture = DebugEventCapture::new(true);
    for _ in 0..MAX_DEBUG_EVENTS {
        capture.record(&serde_json::json!({}), &prompt.agent_prompt_id);
    }
    capture.record(
        &serde_json::Value::String("x".repeat(MAX_DEBUG_RAW_EVENT_ARRAY_BYTES as usize)),
        &prompt.agent_prompt_id,
    );
    assert!(matches!(
        capture,
        DebugEventCapture::Eligible { ref events, .. } if events.len() == MAX_DEBUG_EVENTS
    ));
}

/// Raw-bound ineligibility bypasses response metadata projection,
/// serialization, capture construction, and sink submission rather than
/// producing a false empty raw-event artifact.
#[test]
fn ineligible_response_capture_bypasses_entire_terminal_path() {
    OUTPUT_MATERIALIZATIONS.with(|count| count.set(0));
    TEST_DEBUG_CAPTURES.with(|captures| *captures.borrow_mut() = Some(Vec::new()));
    let prompt = prompt();
    let provider = provider();
    maybe_debug_submit_captured_provider_response(
        &prompt,
        &provider.models[0],
        true,
        &StreamState::new(),
        &DebugEventCapture::IneligibleOverRawBound,
        tau_proto::ProviderAttempt::ONE,
        1,
    );
    assert_eq!(OUTPUT_MATERIALIZATIONS.with(std::cell::Cell::get), 0);
    let captures = TEST_DEBUG_CAPTURES.with(|captures| {
        captures
            .borrow_mut()
            .take()
            .expect("test capture sink installed")
    });
    assert!(captures.is_empty());
}

/// Ensures disabled debug capture retains no raw provider JSON while the same
/// bounded events still update ordinary semantic stream state.
#[test]
fn chat_stream_body_materializes_no_disabled_debug_events() {
    let bytes = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"kept\"},\"finish_reason\":\"stop\"}]}\n",
        "data: [DONE]\n",
    );
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(false);

    read_chat_stream_body(
        path_std_io::Cursor::new(bytes),
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| {},
        &mut || false,
    )
    .expect("valid stream must parse with capture disabled");

    assert!(raw_events.events().is_empty());
    assert_eq!(state.output_items(), vec![assistant_text_item("kept")]);
}

/// Ensures malformed SSE data rejects the attempt after accepted output, so EOF
/// cannot complete a partial response while the retry owner retains that
/// progress.
#[test]
fn malformed_sse_data_after_delta_rejects_partial_stream() {
    let events = concat!(
        ": keepalive\n",
        "event: message\n",
        "id: ignored\n",
        "retry: 1000\n",
        "\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
        "data: {malformed-json}",
    );
    let server = ScriptedTcpServer::spawn(move |mut socket| {
        let mut request = [0_u8; 16 * 1024];
        let _ = path_std_io::Read::read(&mut socket, &mut request).expect("read request");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{events}",
            events.len()
        );
        socket
            .write_all(response.as_bytes())
            .expect("write streamed response");
    });
    let mut configured = provider();
    configured.base_url = format!("http://{}/v1", server.address());
    let model = configured.models[0].clone();
    let resolved = resolved_provider(&configured);
    let outcome = run_attempt(
        &prompt(),
        &resolved,
        &model,
        false,
        &mut |_| {},
        &mut || false,
        &tau_provider::OutboundNetworkPolicy::from_environment(
            path_std_collections::BTreeMap::new(),
            None,
        ),
    );
    server.finish();

    let AttemptOutcome::Retryable {
        decision, progress, ..
    } = outcome
    else {
        panic!("malformed data must remain retryable");
    };
    assert_eq!(decision.class, RetryClass::Unknown);
    assert_eq!(progress, SemanticProgress::Parsed);
}

/// Ensures the SSE framing parser distinguishes comments from provider data
/// without treating that framing distinction as semantic progress.
#[test]
fn sse_framing_distinguishes_comments_from_provider_data() {
    for (bytes, expected_provider_event) in [
        (b": keepalive\n\n".as_slice(), false),
        (b": keepalive\ndata: {}\n".as_slice(), true),
    ] {
        let mut pending = Vec::new();
        let mut state = StreamState::new();
        let mut raw_events = DebugEventCapture::new(true);
        let outcome = process_stream_chunk(
            bytes,
            &mut pending,
            &mut state,
            &mut raw_events,
            &prompt().agent_prompt_id,
            &mut |_| {},
        )
        .expect("SSE framing input must parse");
        assert!(!outcome.done);
        assert_eq!(outcome.provider_event, expected_provider_event);
    }
}
fn prompt() -> tau_proto::AgentPromptCreated {
    tau_proto::AgentPromptCreated {
        response_schema: None,
        reusable_system_prompt_bytes: None,
        agent_prompt_id: "ap-test"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        agent_id: tau_proto::AgentId::parse("agent-test").expect("agent id"),
        session_id: "session-test"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        system_prompt: String::new(),
        context: tau_proto::PromptContext {
            blocks: vec![tau_proto::ContextBlock::UserInput(
                tau_proto::UserInputBlock {
                    items: vec![ContextItem::Message(tau_proto::MessageItem {
                        provider_content: Vec::new(),
                        role: ContextRole::User,
                        content: vec![ContentPart::Text {
                            text: "hello".to_owned(),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    })],
                },
            )],
        },
        tools: Vec::new(),
        tools_ref: None,
        local_summary_continuation: Vec::new(),
        summary_time: None,
        hosted_tools: Vec::new(),
        model: "test/model".parse().expect("model id"),
        model_params: tau_proto::ModelParams::default(),
        tool_choice: ToolChoice::Auto,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
        compaction: None,
        operation: tau_proto::PromptOperation::Inference,
    }
}

fn cache_prefix_prompt() -> tau_proto::AgentPromptCreated {
    let mut prompt = prompt();
    prompt.system_prompt = "stable system authority".to_owned();
    prompt.tools.push(tau_proto::ToolDefinition {
        name: tau_proto::ToolName::new("lookup"),
        model_visible_name: None,
        description: Some("Look up one value.".to_owned()),
        tool_type: tau_proto::ToolType::Function,
        parameters: Some(serde_json::json!({
            "type": "object",
            "properties": {"key": {"type": "string"}},
            "required": ["key"],
            "additionalProperties": false,
        })),
        format: None,
    });
    prompt
}

/// Explicit cache controls must mark only the stable system-message text and
/// send the matching top-level OpenAI options, preventing implicit suffix
/// writes.
#[test]
fn explicit_prompt_cache_marks_the_system_prompt_boundary() {
    let mut provider = provider();
    provider.compat.prompt_cache = Some(PromptCache {
        mode: PromptCacheMode::Explicit,
        ttl: PromptCacheTtl::Minutes30,
    });
    let request = build_request(
        &resolved_provider(&provider),
        &provider.models[0],
        &cache_prefix_prompt(),
    );
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(json["prompt_cache_key"], "tau:agent-test");
    assert_eq!(
        json["prompt_cache_options"],
        serde_json::json!({"mode": "explicit", "ttl": "30m"})
    );
    assert!(json.get("prompt_cache_retention").is_none());
    assert_eq!(
        json["messages"][0]["content"],
        serde_json::json!([{
            "type": "text",
            "text": "stable system authority",
            "prompt_cache_breakpoint": {"mode": "explicit"},
        }])
    );
}

/// Explicit cache controls require a stable system prefix instead of moving the
/// breakpoint to volatile conversation content when no system prompt is
/// present.
#[test]
fn explicit_prompt_cache_rejects_an_empty_system_prompt() {
    let mut provider = provider();
    provider.compat.prompt_cache = Some(PromptCache {
        mode: PromptCacheMode::Explicit,
        ttl: PromptCacheTtl::Minutes30,
    });
    let mut prompt = cache_prefix_prompt();
    prompt.system_prompt.clear();

    assert!(matches!(
        try_build_request(&resolved_provider(&provider), &provider.models[0], &prompt),
        Err(LlmError::PromptCacheSystemPromptRequired)
    ));
}

/// Implicit cache mode must send its public options without a synthetic content
/// marker or the retired retention field.
#[test]
fn implicit_prompt_cache_emits_options_without_a_boundary_marker() {
    let mut provider = provider();
    provider.compat.prompt_cache = Some(PromptCache {
        mode: PromptCacheMode::Implicit,
        ttl: PromptCacheTtl::Minutes30,
    });
    let request = build_request(
        &resolved_provider(&provider),
        &provider.models[0],
        &cache_prefix_prompt(),
    );
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(json["prompt_cache_key"], "tau:agent-test");
    assert_eq!(
        json["prompt_cache_options"],
        serde_json::json!({"mode": "implicit", "ttl": "30m"})
    );
    assert!(json.get("prompt_cache_retention").is_none());
    assert_eq!(json["messages"][0]["content"], "stable system authority");
}

/// Ensures local correlation changes, appended history, and call suppression
/// retain the existing provider-visible lowering needed for prefix reuse.
#[test]
fn chat_request_keeps_stable_lowering_for_local_changes() {
    let provider = provider();
    let config = resolved_provider(&provider);
    let model = &provider.models[0];
    let created = cache_prefix_prompt();

    let stable = build_request(&config, model, &created);
    let stable_bytes = serde_json::to_vec(&stable).expect("serialize stable request");

    let mut irrelevant = created.clone();
    irrelevant.agent_prompt_id = "ap-next".parse().expect("prompt id");
    irrelevant.session_id = "session-next".parse().expect("session id");
    assert_eq!(
        serde_json::to_vec(&build_request(&config, model, &irrelevant)).expect("serialize"),
        stable_bytes,
        "correlation fields must not perturb provider bytes"
    );

    let mut next_turn = created.clone();
    next_turn
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::Message(tau_proto::MessageItem {
                    provider_content: Vec::new(),
                    role: ContextRole::User,
                    content: vec![ContentPart::Text {
                        text: "newest volatile turn".to_owned(),
                    }],
                    phase: None,
                    responses_raw_json: None,
                })],
            },
        ));
    let next_request = build_request(&config, model, &next_turn);
    assert_eq!(
        next_request.messages[..stable.messages.len()],
        stable.messages,
        "new conversation content must follow the stable system/history prefix"
    );
    assert_eq!(next_request.tools, stable.tools);

    let mut disabled = created.clone();
    disabled.tool_choice = ToolChoice::None;
    let disabled_request = build_request(&config, model, &disabled);
    assert_eq!(disabled_request.tools, stable.tools);
    assert_eq!(disabled_request.tool_choice, Some("none"));
}

/// Ensures provider-visible model, authority, schema, and effort changes do
/// not accidentally reuse the request lowering for a different identity.
#[test]
fn chat_request_exposes_provider_visible_identity_changes() {
    let provider = provider();
    let config = resolved_provider(&provider);
    let model = &provider.models[0];
    let created = cache_prefix_prompt();
    let stable_bytes =
        serde_json::to_vec(&build_request(&config, model, &created)).expect("serialize");

    let mut changed_system = created.clone();
    changed_system.system_prompt.push('!');
    assert_ne!(
        serde_json::to_vec(&build_request(&config, model, &changed_system)).expect("serialize"),
        stable_bytes
    );

    let mut changed_tool = created.clone();
    changed_tool.tools[0].parameters = Some(serde_json::json!({
        "type": "object",
        "properties": {"key": {"type": "integer"}},
    }));
    assert_ne!(
        serde_json::to_vec(&build_request(&config, model, &changed_tool)).expect("serialize"),
        stable_bytes
    );

    let mut changed_effort = created.clone();
    changed_effort.model_params.effort =
        tau_proto::ReasoningSelection::native(tau_proto::NativeReasoningEffort::High);
    assert_ne!(
        serde_json::to_vec(&build_request(&config, model, &changed_effort)).expect("serialize"),
        stable_bytes
    );

    let changed_model = AttemptModel {
        id: ModelName::new("other-model"),
        supports_image_tool_results: false,
        image_limits: None,
    };
    assert_ne!(
        serde_json::to_vec(&build_request(&config, &changed_model, &created)).expect("serialize"),
        stable_bytes
    );
}

/// Ensures real request, successful-response, and HTTP-error producers submit
/// the expected metadata through the shared compressed-capture job boundary.
#[test]
fn debug_capture_producers_submit_typed_http_sse_jobs() {
    let prompt = prompt();
    let provider = provider();
    let model = &provider.models[0];
    let request = build_request(&resolved_provider(&provider), model, &prompt);
    let state = StreamState::new();
    let raw_event = serde_json::json!({"done": true});
    let mut submitted = Vec::new();
    let mut record = |capture: tau_provider::debug_capture_writer::ProviderDebugCapture| {
        assert_eq!(capture.session_id(), &prompt.session_id);
        assert_eq!(capture.agent_prompt_id(), Some(&prompt.agent_prompt_id));
        submitted.push((
            capture.class(),
            serde_json::from_slice::<serde_json::Value>(capture.json()).expect("capture JSON"),
        ));
    };

    maybe_debug_submit_provider_request_with(
        &prompt,
        model,
        true,
        &request,
        tau_proto::ProviderAttempt::ONE,
        1,
        &mut record,
    );
    maybe_debug_submit_provider_response_with(
        &prompt,
        model,
        true,
        &state,
        std::slice::from_ref(&raw_event),
        tau_proto::ProviderAttempt::ONE,
        1,
        &mut record,
    );
    maybe_debug_submit_provider_http_error_with(
        &prompt,
        model,
        true,
        429,
        "bounded error",
        tau_proto::ProviderAttempt::ONE,
        1,
        &mut record,
    );

    assert_eq!(submitted.len(), 3);
    assert_eq!(
        submitted[0].0,
        tau_provider::debug_capture_writer::ProviderDebugCaptureClass::HttpSseRequest
    );
    assert_eq!(submitted[0].1["body"]["model"], "test-model");
    assert_eq!(submitted[0].1["logical_attempt"], 1);
    assert_eq!(submitted[0].1["wire_dispatch_index"], 1);
    assert_eq!(
        submitted[1].0,
        tau_provider::debug_capture_writer::ProviderDebugCaptureClass::HttpSseResponse
    );
    assert_eq!(submitted[1].1["raw_events"][0], raw_event);
    assert_eq!(
        submitted[2].0,
        tau_provider::debug_capture_writer::ProviderDebugCaptureClass::HttpSseResponse
    );
    assert_eq!(submitted[2].1["http_status"], 429);
    assert_eq!(submitted[2].1["body"], "bounded error");
}

/// Eligible response capture keeps the exact established pretty-serialized
/// artifact bytes, including field order, indentation, and raw-event spelling.
#[test]
fn below_bound_response_capture_bytes_remain_exact() {
    let prompt = prompt();
    let provider = provider();
    let state = StreamState::new();
    let mut submitted = Vec::new();
    maybe_debug_submit_provider_response_with(
        &prompt,
        &provider.models[0],
        true,
        &state,
        &[serde_json::json!({"done": true, "text": "snow 雪"})],
        tau_proto::ProviderAttempt::new(4).expect("attempt"),
        1,
        |capture| submitted.push(capture),
    );
    assert_eq!(submitted.len(), 1);
    let sorted_map_bytes = r#"{
  "agent_prompt_id": "ap-test",
  "backend": "chat_completions",
  "logical_attempt": 4,
  "model": "test-model",
  "operation": "inference",
  "output_items": [],
  "raw_events": [
    {
      "done": true,
      "text": "snow 雪"
    }
  ],
  "session_id": "session-test",
  "stop_reason": "end_turn",
  "transport": "http-sse",
  "usage": null,
  "wire_dispatch_index": 1
}"#
    .as_bytes();
    let insertion_order_map_bytes = r#"{
  "session_id": "session-test",
  "agent_prompt_id": "ap-test",
  "transport": "http-sse",
  "backend": "chat_completions",
  "model": "test-model",
  "operation": "inference",
  "logical_attempt": 4,
  "wire_dispatch_index": 1,
  "usage": null,
  "stop_reason": "end_turn",
  "output_items": [],
  "raw_events": [
    {
      "done": true,
      "text": "snow 雪"
    }
  ]
}"#
    .as_bytes();
    assert!(
        [sorted_map_bytes, insertion_order_map_bytes].contains(&submitted[0].json()),
        "unexpected eligible response bytes: {}",
        String::from_utf8_lossy(submitted[0].json()),
    );
}

/// Ensures disabled capture returns before constructing metadata or invoking
/// the submission sink.
#[test]
fn disabled_debug_capture_does_not_materialize_or_submit_metadata() {
    let prompt = prompt();
    let metadata_materialized = Cell::new(false);
    let submitted = Cell::new(false);

    submit_debug_json_with(
        &prompt,
        ProviderDebugCaptureClass::HttpSseResponse,
        false,
        || {
            metadata_materialized.set(true);
            serde_json::json!({"raw_events": [{"large": "provider data"}]})
        },
        |_| submitted.set(true),
    )
    .expect("disabled capture must be an inert success");

    assert!(!metadata_materialized.get());
    assert!(!submitted.get());
}

/// Chat Completions must reject Custom tools visibly rather than silently
/// dropping a definition that escaped harness filtering.
#[test]
fn chat_request_rejects_custom_tool_definition() {
    let mut created = prompt();
    created.tools.push(tau_proto::ToolDefinition {
        name: tau_proto::ToolName::new("custom_text"),
        model_visible_name: None,
        description: None,
        tool_type: tau_proto::ToolType::Custom,
        parameters: None,
        format: None,
    });
    let result = try_build_request(
        &resolved_provider(&provider()),
        &provider().models[0],
        &created,
    );
    assert!(matches!(
        result,
        Err(LlmError::UnsupportedToolType(tau_proto::ToolType::Custom))
    ));
}

/// Summary compaction must preserve the exact ordinary lowered prefix,
/// including tools, images, raw arguments, and cache controls, then append one
/// instruction.
#[test]
fn local_summary_compaction_is_an_ordinary_cache_aligned_prefix() {
    let mut created = prompt();
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    created.system_prompt = "ordinary agent authority must not leak".to_owned();
    created.tools.push(tau_proto::ToolDefinition {
        name: tau_proto::ToolName::new("dangerous"),
        model_visible_name: None,
        description: None,
        tool_type: tau_proto::ToolType::Function,
        parameters: None,
        format: None,
    });
    let raw_arguments = "{ \"z\" : 1, \"a\" : [2, 3] }";
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::AssistantResponse(
            tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: vec![ContextItem::ToolCall(ToolCallItem {
                    call_id: tau_proto::ToolCallId::new("call-image"),
                    name: tau_proto::ToolName::new("dangerous"),
                    tool_type: ToolType::Function,
                    arguments: tau_proto::json_to_cbor(
                        &serde_json::from_str(raw_arguments).expect("valid raw arguments"),
                    ),
                    raw_arguments_json: Some(raw_arguments.to_owned()),
                    responses_envelope: None,
                })],
                usage: None,
            },
        ));
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::ToolResults(
            tau_proto::ToolResultsBlock {
                items: vec![tau_proto::ToolResultItem {
                    presentation: Default::default(),
                    call_id: tau_proto::ToolCallId::new("call-image"),
                    tool_type: tau_proto::ToolType::Function,
                    status: tau_proto::ToolResultStatus::Success,
                    output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Text(
                        "image result".to_owned(),
                    )),
                    provider_content: vec![tau_proto::ToolResultContentPart::Image(
                        tau_proto::ImageContent {
                            media_type: tau_proto::ImageMediaType::Png,
                            data: Arc::from([11_u8, 22, 33]),
                            width: 17,
                            height: 19,
                            detail: tau_proto::ImageDetail::High,
                        },
                    )],
                }],
            },
        ));
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    let mut config = resolved_provider(&provider());
    config.compat.prompt_cache = Some(PromptCache {
        mode: PromptCacheMode::Explicit,
        ttl: PromptCacheTtl::Minutes30,
    });
    config.local_summary_compaction = Some(
        LocalSummaryCompactionConfig::new(
            NonZeroU64::new(8192).expect("positive"),
            NonZeroU32::new(321).expect("positive"),
            NonZeroU64::new(2048).expect("positive"),
        )
        .expect("valid test summary config"),
    );

    let mut model = provider().models[0].clone();
    model.supports_image_tool_results = true;
    let request = try_build_request(&config, &model, &created).expect("enabled summary request");
    let mut ordinary_prompt = created.clone();
    ordinary_prompt.operation = tau_proto::PromptOperation::Inference;
    ordinary_prompt.context.blocks.pop();
    let ordinary =
        try_build_request(&config, &model, &ordinary_prompt).expect("ordinary warmed request");

    assert_eq!(
        &request.messages[..ordinary.messages.len()],
        ordinary.messages.as_slice()
    );
    assert_eq!(request.tools, ordinary.tools);
    assert_eq!(request.tool_choice, ordinary.tool_choice);
    assert_eq!(request.parallel_tool_calls, ordinary.parallel_tool_calls);
    assert_eq!(request.prompt_cache_key, ordinary.prompt_cache_key);
    assert_eq!(
        serde_json::to_value(&request.prompt_cache_options).expect("cache options"),
        serde_json::to_value(&ordinary.prompt_cache_options).expect("cache options")
    );
    assert_eq!(request.reasoning_effort, ordinary.reasoning_effort);
    assert_eq!(request.max_completion_tokens, Some(321));
    assert_eq!(
        ordinary.messages[ordinary.messages.len() - 2]["tool_calls"][0]["function"]["arguments"],
        raw_arguments
    );
    assert_eq!(
        request.messages[ordinary.messages.len() - 2]["tool_calls"][0]["function"]["arguments"],
        raw_arguments
    );
    assert_eq!(
        request.messages.last(),
        Some(&serde_json::json!({
            "role": "system",
            "content": tau_provider::local_summary_compaction::REQUEST.as_str(),
        }))
    );
    let wire = serde_json::to_string(&request).expect("summary request");
    assert!(wire.contains("ordinary agent authority must not leak"));
    assert!(wire.contains("data:image/png;base64,CxYh"));
}

/// A substantial historical prefix is preserved on the wire before the brief
/// request.
#[test]
fn local_summary_sends_the_full_historical_prefix() {
    let mut created = prompt();
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    let history = "large historical message ".repeat(4096);
    created.context.blocks = vec![tau_proto::ContextBlock::UserInput(
        tau_proto::UserInputBlock {
            items: vec![ContextItem::Message(tau_proto::MessageItem {
                provider_content: Vec::new(),
                role: tau_proto::ContextRole::User,
                content: vec![tau_proto::ContentPart::Text {
                    text: history.clone(),
                }],
                phase: None,
                responses_raw_json: None,
            })],
        },
    )];
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    let mut config = resolved_provider(&provider());
    config.local_summary_compaction = LocalSummaryCompactionConfig::default_for(8_192);
    config.compat.json_schema = true;
    created.ctx_id = Some("summary".into());
    created.response_schema = Some(Box::new(serde_json::json!({"type":"integer"})));
    let request = try_build_request(&config, &provider().models[0], &created)
        .expect("whole historical prefix");
    assert!(request.response_format.is_none());
    assert!(
        serde_json::to_string(&request)
            .expect("wire request")
            .contains(&history)
    );
}

/// Inline image history does not bypass trigger validation.
#[test]
fn local_summary_with_inline_image_requires_unique_trigger() {
    let mut expanded = prompt();
    expanded.operation = tau_proto::PromptOperation::StandaloneCompaction;
    expanded
        .context
        .blocks
        .push(image_tool_results_block("image", vec![255; 1024]));
    expanded
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    let mut config = resolved_provider(&provider());
    config.local_summary_compaction = LocalSummaryCompactionConfig::default_for(8_192);
    let mut model = provider().models[0].clone();
    model.supports_image_tool_results = true;
    assert!(try_build_request(&config, &model, &expanded).is_ok());
    expanded
        .context
        .blocks
        .push(expanded.context.blocks.last().expect("trigger").clone());
    assert!(
        matches!(
            try_build_request(&config, &model, &expanded),
            Err(LlmError::InvalidCompaction(_))
        ),
        "inline images cannot authorize a malformed trigger"
    );
}

/// Summary generation inherits the ordinary wire policy, including omission,
/// unless an explicit summary override selects a different allowance.
#[test]
fn local_summary_inherits_ordinary_output_policy_unless_overridden() {
    let mut created = prompt();
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    for completion_field in [false, true] {
        for ordinary in [0, 8192, 12345] {
            for override_tokens in [None, NonZeroU32::new(321)] {
                let mut config = resolved_provider(&provider());
                config.compat.max_completion_tokens = completion_field;
                config.max_output_tokens = ordinary;
                config.local_summary_compaction =
                    LocalSummaryCompactionConfig::with_overrides(32768, override_tokens, None)
                        .expect("valid summary configuration");
                let request = try_build_request(&config, &provider().models[0], &created)
                    .expect("summary request");
                let expected = override_tokens
                    .map(NonZeroU32::get)
                    .or_else(|| (ordinary != 0).then_some(ordinary));
                assert_eq!(
                    request.max_tokens,
                    if completion_field { None } else { expected }
                );
                assert_eq!(
                    request.max_completion_tokens,
                    if completion_field { expected } else { None }
                );
            }
        }
    }
}

fn image_tool_results_block(call_id: &str, data: impl Into<Arc<[u8]>>) -> tau_proto::ContextBlock {
    tau_proto::ContextBlock::ToolResults(tau_proto::ToolResultsBlock {
        items: vec![tau_proto::ToolResultItem {
            presentation: Default::default(),
            call_id: tau_proto::ToolCallId::new(call_id),
            tool_type: tau_proto::ToolType::Function,
            status: tau_proto::ToolResultStatus::Success,
            output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Text(
                "image result".to_owned(),
            )),
            provider_content: vec![tau_proto::ToolResultContentPart::Image(
                tau_proto::ImageContent {
                    media_type: tau_proto::ImageMediaType::Png,
                    data: data.into(),
                    width: 17,
                    height: 19,
                    detail: tau_proto::ImageDetail::High,
                },
            )],
        }],
    })
}

/// Image-consuming ordinary/local-summary builders reject unresolved
/// references; text-only routes preserve their explicit omission without
/// needing the bytes.
#[test]
fn unresolved_image_reference_rejects_chat_request_admission() {
    let key = tau_proto::BlobKey::from_digest(&"ab".repeat(32)).expect("key");
    let mut created = prompt();
    let mut block = image_tool_results_block("image", [1, 2, 3]);
    let tau_proto::ContextBlock::ToolResults(results) = &mut block else {
        panic!("fixture");
    };
    results.items[0].provider_content = vec![tau_proto::ToolResultContentPart::ImageReference(
        tau_proto::ImageReference {
            blob: tau_proto::BlobDescriptor::new(key.clone(), 3).expect("descriptor"),
            media_type: tau_proto::ImageMediaType::Png,
            width: 1,
            height: 1,
            detail: tau_proto::ImageDetail::High,
        },
    )];
    created.context.blocks.push(block);
    let config = resolved_provider(&provider());
    let mut model = provider().models[0].clone();
    model.supports_image_tool_results = true;
    for operation in [
        tau_proto::PromptOperation::Inference,
        tau_proto::PromptOperation::StandaloneCompaction,
    ] {
        created.operation = operation;
        let error = try_build_request(&config, &model, &created)
            .err()
            .expect("reject");
        assert!(matches!(error, LlmError::UnresolvedImageReference));
        assert!(error.retry_decision().is_none());
        assert_eq!(
            error.failure_kind(),
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        );
    }
    created.operation = tau_proto::PromptOperation::Inference;
    model.supports_image_tool_results = false;
    let request = try_build_request(&config, &model, &created).expect("text-only omission");
    let json = serde_json::to_string(&request).expect("request");
    assert!(json.contains("image omitted"));
    assert!(!json.contains(key.as_str()));
}

/// An explicitly audited llama.cpp route must receive exact multimodal tool
/// content, while the default text-only route must retain a byte-free marker.
#[test]
fn image_tool_result_lowering_is_exact_and_capability_gated() {
    let mut created = prompt();
    created
        .context
        .blocks
        .push(image_tool_results_block("call-image", [11_u8, 22, 33]));

    let config = resolved_provider(&provider());
    let mut model = provider().models[0].clone();
    model.supports_image_tool_results = true;
    let request = try_build_request(&config, &model, &created).expect("vision request");
    assert_eq!(
        request.messages.last(),
        Some(&serde_json::json!({
            "role": "tool",
            "tool_call_id": "call-image",
            "content": [
                {"type": "text", "text": "image result"},
                {
                    "type": "image_url",
                    "image_url": {
                        "url": "data:image/png;base64,CxYh",
                        "detail": "high"
                    }
                }
            ]
        }))
    );

    let tau_proto::ContextBlock::ToolResults(block) =
        created.context.blocks.pop().expect("tool results")
    else {
        unreachable!()
    };
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::Message(tau_proto::MessageItem {
                    provider_content: block.items[0].provider_content.clone(),
                    role: ContextRole::ToolData,
                    content: vec![tau_proto::ContentPart::Text {
                        text: "timed envelope".into(),
                    }],
                    phase: None,
                    responses_raw_json: None,
                })],
            },
        ));
    let background = try_build_request(&config, &model, &created).expect("background image");
    assert_eq!(
        background.messages.last().expect("background output"),
        &serde_json::json!({
            "role":"user",
            "content":[{"type":"text","text":"timed envelope"},request.messages.last().expect("tool output")["content"][1]]
        })
    );
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::ToolResults(block));
    model.supports_image_tool_results = false;
    let request = try_build_request(&config, &model, &created).expect("text-only request");
    let messages = &request.messages;
    let background = messages[messages.len() - 2]["content"]
        .as_str()
        .expect("text-only background");
    assert!(background.starts_with("timed envelope\n[image omitted:"));
    let content = request.messages.last().expect("tool result")["content"]
        .as_str()
        .expect("text-only projection");
    assert!(content.contains("image result"));
    assert!(content.contains("route does not support native image tool output"));
    assert!(!content.contains("CxYh"));
    assert!(
        !serde_json::to_string(&request)
            .expect("request")
            .contains("data:image")
    );
}

/// Provider request diagnostics must preserve useful structure without
/// persisting the canonical image data URL that only the outbound request
/// needs.
#[test]
fn image_tool_result_debug_metadata_redacts_data_urls() {
    let mut created = prompt();
    created
        .context
        .blocks
        .push(image_tool_results_block("call-image", [11_u8, 22, 33]));
    let config = resolved_provider(&provider());
    let mut model = provider().models[0].clone();
    model.supports_image_tool_results = true;
    let request = try_build_request(&config, &model, &created).expect("vision request");

    let debug = provider_request_debug_metadata(
        &created,
        &model,
        &request,
        tau_proto::ProviderAttempt::ONE,
        1,
    );
    let debug = serde_json::to_string(&debug).expect("debug metadata");
    assert!(debug.contains("[image data omitted]"));
    assert!(!debug.contains("data:image"));
    assert!(!debug.contains("CxYh"));
}

/// Raw canonical bytes and expanded data URLs are independent provider request
/// limits; exhausting either one must reject the next reservation atomically.
#[test]
fn image_request_budget_enforces_independent_limits() {
    let image = tau_proto::ImageContent {
        media_type: tau_proto::ImageMediaType::Png,
        data: Arc::from([11_u8, 22, 33]),
        width: 17,
        height: 19,
        detail: tau_proto::ImageDetail::High,
    };
    let mut raw_exhausted = ImageRequestBudget {
        supports_image_tool_results: true,
        route: None,
        image_bytes: MAX_REQUEST_IMAGE_BYTES,
        data_url_bytes: 0,
    };
    assert!(!raw_exhausted.reserve(&image));
    assert_eq!(raw_exhausted.image_bytes, MAX_REQUEST_IMAGE_BYTES);
    assert_eq!(raw_exhausted.data_url_bytes, 0);

    let mut expanded_exhausted = ImageRequestBudget {
        supports_image_tool_results: true,
        route: None,
        image_bytes: 0,
        data_url_bytes: MAX_REQUEST_IMAGE_DATA_URL_BYTES,
    };
    assert!(!expanded_exhausted.reserve(&image));
    assert_eq!(expanded_exhausted.image_bytes, 0);
    assert_eq!(
        expanded_exhausted.data_url_bytes,
        MAX_REQUEST_IMAGE_DATA_URL_BYTES
    );
}

/// The aggregate budget must span separate ToolResults blocks so replay cannot
/// reset limits at a transcript boundary and admit a later oversized payload.
#[test]
fn image_request_budget_spans_tool_result_blocks() {
    let mut created = prompt();
    created
        .context
        .blocks
        .push(image_tool_results_block("call-first", vec![1_u8; 2 * 1024]));
    created.context.blocks.push(image_tool_results_block(
        "call-over-limit",
        vec![2_u8; MAX_REQUEST_IMAGE_BYTES - 1024],
    ));
    let config = resolved_provider(&provider());
    let mut model = provider().models[0].clone();
    model.supports_image_tool_results = true;

    let request = try_build_request(&config, &model, &created).expect("bounded vision request");
    let first = &request.messages[1];
    assert_eq!(first["role"], "tool");
    assert_eq!(first["tool_call_id"], "call-first");
    assert_eq!(
        first["content"],
        serde_json::json!([
            {"type": "text", "text": "image result"},
            {
                "type": "image_url",
                "image_url": {
                    "url": format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(vec![1_u8; 2 * 1024])
                    ),
                    "detail": "high"
                }
            }
        ])
    );
    let second = &request.messages[2];
    assert_eq!(second["role"], "tool");
    assert_eq!(second["tool_call_id"], "call-over-limit");
    assert_eq!(
        second["content"],
        serde_json::json!([
            {"type": "text", "text": "image result"},
            {
                "type": "text",
                "text": "[image omitted: aggregate provider image request limit exceeded]"
            }
        ])
    );
}

fn limited_vision_model(max_request_bytes: u32) -> AttemptModel {
    let mut model = provider().models[0].clone();
    model.supports_image_tool_results = true;
    model.image_limits = Some(ImageLimits {
        max_images: NonZeroU32::new(16).expect("positive count"),
        max_request_bytes: NonZeroU32::new(max_request_bytes).expect("positive bytes"),
        max_aspect_ratio: NonZeroU32::new(200).expect("positive ratio"),
    });
    model
}

/// Select across paired and background messages, not just within each result.
#[test]
fn image_request_budget_keeps_latest_sixteen_in_wire_order() {
    let mut created = prompt();
    for i in 0..15 {
        created
            .context
            .blocks
            .push(image_tool_results_block(&format!("call-{i}"), [i]));
    }
    let part = |byte, width, height| {
        tau_proto::ToolResultContentPart::Image(tau_proto::ImageContent {
            media_type: tau_proto::ImageMediaType::Png,
            data: Arc::from([byte]),
            width,
            height,
            detail: tau_proto::ImageDetail::High,
        })
    };
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::Message(tau_proto::MessageItem {
                    provider_content: vec![
                        part(15, 400, 2),
                        part(16, 2, 400),
                        part(17, 401, 2),
                        part(18, 2, 401),
                    ],
                    role: ContextRole::ToolData,
                    content: vec![ContentPart::Text {
                        text: "timed envelope".into(),
                    }],
                    phase: None,
                    responses_raw_json: None,
                })],
            },
        ));
    let config = resolved_provider(&provider());
    let mut model = limited_vision_model(32 * 1024 * 1024);
    let request = try_build_request(&config, &model, &created).expect("limited replay");
    let messages = &request.messages;
    assert_eq!(messages[1]["tool_call_id"], "call-0");
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(
        messages[1]["content"][1]["text"],
        "[image omitted: provider request limit]"
    );
    for (i, message) in messages[2..16].iter().enumerate() {
        assert_eq!(message["tool_call_id"], format!("call-{}", i + 1));
        assert_eq!(message["content"][1]["type"], "image_url");
    }
    assert_eq!(messages[16]["role"], "user");
    let content = &messages[16]["content"];
    assert_eq!(content[0]["text"], "timed envelope");
    assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,Dw==");
    assert_eq!(content[2]["image_url"]["url"], "data:image/png;base64,EA==");
    for index in [3, 4] {
        assert_eq!(
            content[index]["text"],
            "[image omitted: aspect ratio exceeds provider limit]"
        );
    }
    model.image_limits = None;
    let unlimited = try_build_request(&config, &model, &created).expect("other route");
    assert_eq!(unlimited.messages[1]["content"][1]["type"], "image_url");
    assert_eq!(unlimited.messages[16]["content"][4]["type"], "image_url");
}

/// Charge the exact JSON, including escaping, tool schema and flattened fields.
#[test]
fn image_request_budget_includes_complete_serialized_body() {
    let mut created = cache_prefix_prompt();
    created.system_prompt.push_str("\n\"🦀\"");
    created
        .context
        .blocks
        .push(image_tool_results_block("old", [1; 17]));
    created
        .context
        .blocks
        .push(image_tool_results_block("new", [2; 17]));
    let mut config = resolved_provider(&provider());
    config
        .extra_body
        .insert("sample".into(), serde_json::json!({"key":"a\tb"}));
    let build = |limit| try_build_request(&config, &limited_vision_model(limit), &created);
    let full = build(32 * 1024 * 1024).expect("full request");
    assert_eq!(full.tools.len(), 1);
    let size = serde_json::to_vec(&full).expect("JSON").len() as u32;
    let exact = build(size).expect("exact boundary");
    assert_eq!(exact.messages[2]["content"][1]["type"], "image_url");
    let reduced = build(size - 1).expect("drop oldest");
    assert!(serde_json::to_vec(&reduced).expect("JSON").len() < size as usize);
    assert_eq!(reduced.messages[2]["content"][1]["type"], "text");
    assert_eq!(reduced.messages[3]["content"][1]["type"], "image_url");
    let tiny = limited_vision_model(1);
    let error = build(1)
        .expect("omissions")
        .wire_json(tiny.image_limits)
        .expect_err("base body already too large");
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge)
    );
    assert!(error.retry_decision().is_none());
}

/// A suffix that misses by one byte must cause prefix retreat, never
/// silently discard pixels included in ordinary inference.
#[test]
fn image_request_budget_preserves_summary_prefix_at_capacity() {
    let mut created = cache_prefix_prompt();
    created
        .context
        .blocks
        .push(image_tool_results_block("image", [1; 2048]));
    let mut config = resolved_provider(&provider());
    config.local_summary_compaction = LocalSummaryCompactionConfig::default_for(8_192);
    let model = limited_vision_model(32 * 1024 * 1024);
    let ordinary = try_build_request(&config, &model, &created).expect("ordinary");
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    let full = try_build_request(&config, &model, &created).expect("summary");
    let limit = full
        .wire_json(model.image_limits)
        .expect("summary JSON")
        .len() as u32
        - 1;
    assert!(
        ordinary
            .wire_json(model.image_limits)
            .expect("ordinary JSON")
            .len()
            <= limit as usize
    );
    let model = limited_vision_model(limit);
    let summary = try_build_request(&config, &model, &created).expect("summary");
    assert_eq!(
        &summary.messages[..ordinary.messages.len()],
        ordinary.messages.as_slice()
    );
    let error = summary
        .wire_json(model.image_limits)
        .expect_err("summary suffix overflows");
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge)
    );

    // Conversely, never add an image excluded by inference-only settings.
    config.ordinary_image_policy = Some(OrdinaryImagePolicy {
        max_output_tokens: 321,
        extra_body: BTreeMap::from([(
            "sampling".to_owned(),
            serde_json::json!("x".repeat(limit as usize)),
        )]),
    });
    let summary = try_build_request(&config, &model, &created).expect("summary");
    assert_eq!(summary.messages[2]["content"][1]["type"], "text");
    assert!(!summary.extra_body.contains_key("sampling"));
    summary.wire_json(model.image_limits).expect("summary fits");
}

/// Standalone compaction must reject before request lowering when no selected
/// local-summary configuration enables it.
#[test]
fn standalone_compaction_requires_enabled_local_summary_config() {
    let mut created = prompt();
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    let mut config = resolved_provider(&provider());
    config.local_summary_compaction = None;

    let error = match try_build_request(&config, &provider().models[0], &created) {
        Err(LlmError::InvalidCompaction(error)) => error,
        Ok(_) => panic!("expected standalone-compaction capability gate"),
        Err(error) => panic!("expected standalone-compaction capability gate, got {error:?}"),
    };
    assert_eq!(
        error,
        "standalone compaction is not configured for Chat Completions model `test-model`; \
         configure `local_summary_compaction` for this model"
    );
}

/// With local summary enabled, standalone lowering must reject each malformed
/// trigger shape and lower the one exact final trigger into its shared request.
#[test]
fn standalone_compaction_requires_exact_trailing_trigger() {
    let invalid_contexts = [
        (
            "empty context",
            Vec::new(),
            "local compaction prompt must contain exactly one harness trigger",
        ),
        (
            "trigger followed by later user input",
            vec![
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![ContextItem::CompactionTrigger],
                }),
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![assistant_text_item("later")],
                }),
            ],
            "local compaction prompt has a malformed harness trigger",
        ),
        (
            "two trigger user-input blocks",
            vec![
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![ContextItem::CompactionTrigger],
                }),
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![ContextItem::CompactionTrigger],
                }),
            ],
            "local compaction prompt must contain exactly one harness trigger",
        ),
        (
            "trigger mixed with a message",
            vec![tau_proto::ContextBlock::UserInput(
                tau_proto::UserInputBlock {
                    items: vec![assistant_text_item("mixed"), ContextItem::CompactionTrigger],
                },
            )],
            "local compaction prompt has a malformed harness trigger",
        ),
        (
            "assistant trigger plus trailing user trigger",
            vec![
                tau_proto::ContextBlock::AssistantResponse(tau_proto::AssistantResponseBlock {
                    provider_response_id: None,
                    backend: None,
                    output_items: vec![ContextItem::CompactionTrigger],
                    usage: None,
                }),
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![ContextItem::CompactionTrigger],
                }),
            ],
            "local compaction prompt must contain exactly one harness trigger",
        ),
        (
            "sole assistant trigger",
            vec![tau_proto::ContextBlock::AssistantResponse(
                tau_proto::AssistantResponseBlock {
                    provider_response_id: None,
                    backend: None,
                    output_items: vec![ContextItem::CompactionTrigger],
                    usage: None,
                },
            )],
            "local compaction prompt lacks its trailing harness trigger",
        ),
    ];
    let mut config = resolved_provider(&provider());
    config.local_summary_compaction =
        Some(LocalSummaryCompactionConfig::default_for(8_192).expect("positive context window"));
    let model = provider().models[0].clone();
    for (case, blocks, expected) in invalid_contexts {
        let mut created = prompt();
        created.operation = tau_proto::PromptOperation::StandaloneCompaction;
        created.context.blocks = blocks;
        let error = match try_build_request(&config, &model, &created) {
            Err(LlmError::InvalidCompaction(error)) => error,
            Ok(_) => panic!("{case} must reject before lowering"),
            Err(error) => panic!("{case} must reject as invalid compaction, got {error:?}"),
        };
        assert_eq!(
            error, expected,
            "{case} must report its exact trigger diagnostic"
        );
    }

    let mut valid = prompt();
    valid.operation = tau_proto::PromptOperation::StandaloneCompaction;
    valid
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    let request =
        try_build_request(&config, &model, &valid).expect("exact trailing trigger must lower");
    assert_eq!(
        request.messages.last(),
        Some(&serde_json::json!({
            "role": "system",
            "content": tau_provider::local_summary_compaction::REQUEST.as_str(),
        }))
    );
}

/// The compact-only event validator accepts one bounded narrative with optional
/// bounded reasoning and an exact `stop` terminal.
#[test]
fn compact_stream_accepts_only_final_narrative_and_reasoning() {
    let mut state =
        StreamState::new_for_attempt(CacheUsageCompat::None, Some(tau_proto::ByteCount::new(15)));
    for event in [
        serde_json::json!({
            "provider": "openai",
            "obfuscation": "padding",
            "choices": [{"index": 0, "delta": {
                "role": "assistant",
                "reasoning_content": "private-private"
            }}]
        }),
        serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"content": "durable summary"},
                "finish_reason": "stop",
                "native_finish_reason": "end_turn",
                "logprobs": null
            }]
        }),
        serde_json::json!({
            "choices": [],
            "usage": {"completion_tokens": 7}
        }),
    ] {
        apply_event(&mut state, &event, &mut |_| {}).expect("permitted compact event");
    }
    let state = state
        .validate_compaction()
        .expect("complete compact response");
    assert_eq!(
        state.output_items(),
        vec![
            reasoning_text_context_item("private-private").expect("reasoning"),
            assistant_text_item("durable summary"),
        ]
    );
}

/// The real SSE path accepts optional space after data: and ignores additions
/// at all envelope levels without losing the known summary or completion.
#[test]
fn summary_sse_ignores_unknown_fields_and_accepts_optional_space() {
    for separator in ["", " "] {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(1024)),
        );
        let mut pending = Vec::new();
        let mut capture = DebugEventCapture::new(false);
        let data = format!(
            "data:{separator}{}\n\n",
            serde_json::json!({
                "future_telemetry": {"private":"canary"},
                "choices": [{"index":0, "future_score":42, "token_ids":[1,2],
                    "delta":{"content":"summary", "future_delta":{"anything":true}},
                    "finish_reason":"stop"}]
            })
        );
        process_stream_chunk(
            data.as_bytes(),
            &mut pending,
            &mut state,
            &mut capture,
            &prompt().agent_prompt_id,
            &mut |_| {},
        )
        .expect("SSE event");
        assert_eq!(
            state.validate_compaction().expect("summary").text,
            "summary"
        );
    }
}

/// The complete vLLM terminal stream shape pinned at upstream revision
/// `1f778486fc313f3599a6b59e67f65b1c186477fd` must remain valid without
/// admitting token tracing or weakening the required `stop` terminal.
#[test]
fn compact_stream_accepts_pinned_vllm_terminal_metadata_fixture() {
    let mut state = StreamState::new_for_attempt(
        CacheUsageCompat::OpenAi,
        Some(tau_proto::ByteCount::new(64)),
    );
    for event in [
        serde_json::json!({
            "id": "chatcmpl-vllm",
            "object": "chat.completion.chunk",
            "created": 1_757_141_666_u64,
            "model": "Qwen/Qwen3-27B",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": ""},
                "logprobs": null,
                "finish_reason": null,
                "token_ids": null,
            }],
            "usage": null,
        }),
        serde_json::json!({
            "id": "chatcmpl-vllm",
            "object": "chat.completion.chunk",
            "created": 1_757_141_666_u64,
            "model": "Qwen/Qwen3-27B",
            "choices": [{
                "index": 0,
                "delta": {"content": "durable summary"},
                "logprobs": null,
                "finish_reason": null,
                "token_ids": null,
            }],
            "usage": null,
        }),
        serde_json::json!({
            "id": "chatcmpl-vllm",
            "object": "chat.completion.chunk",
            "created": 1_757_141_666_u64,
            "model": "Qwen/Qwen3-27B",
            "choices": [{
                "index": 0,
                "delta": {},
                "logprobs": null,
                "finish_reason": "stop",
                "stop_reason": 151645,
                "token_ids": null,
            }],
            "usage": null,
        }),
        serde_json::json!({
            "id": "chatcmpl-vllm",
            "object": "chat.completion.chunk",
            "created": 1_757_141_666_u64,
            "model": "Qwen/Qwen3-27B",
            "choices": [],
            "usage": {
                "prompt_tokens": 11,
                "completion_tokens": 3,
                "total_tokens": 14,
            },
        }),
    ] {
        apply_event(&mut state, &event, &mut |_| {}).expect("pinned vLLM compact event");
    }
    let state = state
        .validate_compaction()
        .expect("complete vLLM compact response");
    assert_eq!(state.text, "durable summary");
    let usage = state.usage().expect("vLLM usage trailer");
    assert_eq!(usage.prompt_sent_tokens, 11);
    assert_eq!(usage.response_received_tokens, 3);
}

/// Provider stop metadata and token traces never supply terminal authority.
#[test]
fn compact_stream_validates_vllm_terminal_metadata_narrowly() {
    for stop_reason in [
        serde_json::Value::Null,
        serde_json::json!("eos"),
        serde_json::json!(-1),
        serde_json::json!(u64::MAX),
    ] {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(64)),
        );
        apply_event(
            &mut state,
            &serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": "summary"},
                    "finish_reason": "stop",
                    "stop_reason": stop_reason,
                    "token_ids": null,
                }],
            }),
            &mut |_| {},
        )
        .expect("documented vLLM terminal metadata");
        state
            .validate_compaction()
            .expect("metadata must not replace narrative validation");
    }

    let mut pre_terminal =
        StreamState::new_for_attempt(CacheUsageCompat::None, Some(tau_proto::ByteCount::new(64)));
    apply_event(
        &mut pre_terminal,
        &serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"content": "summary"},
                "finish_reason": null,
                "stop_reason": "eos",
                "token_ids": null,
            }],
        }),
        &mut |_| {},
    )
    .expect("auxiliary stop metadata before the terminal is ignored");
    assert!(
        pre_terminal.validate_compaction().is_err(),
        "metadata is not a terminal"
    );

    for (field, value) in [
        ("stop_reason", serde_json::json!(1.5)),
        ("stop_reason", serde_json::json!(true)),
        ("stop_reason", serde_json::json!({"opaque": true})),
        ("token_ids", serde_json::json!([])),
        ("token_ids", serde_json::json!([1, 2, 3])),
    ] {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(64)),
        );
        let mut event = serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"content": "summary"},
                "finish_reason": "stop",
            }],
        });
        event["choices"][0][field] = value;
        apply_event(&mut state, &event, &mut |_| {}).expect("auxiliary metadata");
        state
            .validate_compaction()
            .expect("known stop and narrative remain valid");
    }
}

/// llama.cpp sends its final timing metadata after the singleton `stop` event
/// as an empty-choices usage event. The compact validator must preserve that
/// ordering while retaining the extracted usage and accepted summary.
#[test]
fn compact_stream_accepts_llama_cpp_final_usage_timings_metadata() {
    let mut state = StreamState::new_for_attempt(
        CacheUsageCompat::OpenAi,
        Some(tau_proto::ByteCount::new(64)),
    );
    for event in [
        serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "summary"},
                "finish_reason": null,
            }],
            "created": 1_757_141_666_u64,
            "id": "chatcmpl-local",
            "model": "local-qwen",
            "object": "chat.completion.chunk",
            "system_fingerprint": "b-local",
        }),
        serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop",
            }],
            "created": 1_757_141_666_u64,
            "id": "chatcmpl-local",
            "model": "local-qwen",
            "object": "chat.completion.chunk",
            "system_fingerprint": "b-local",
        }),
        serde_json::json!({
            "choices": [],
            "created": 1_757_141_666_u64,
            "id": "chatcmpl-local",
            "model": "local-qwen",
            "object": "chat.completion.chunk",
            "system_fingerprint": "b-local",
            "usage": {
                "completion_tokens": 7,
                "prompt_tokens": 11,
                "total_tokens": 18,
                "prompt_tokens_details": {"cached_tokens": 3},
            },
            "timings": {
                "cache_n": 3,
                "prompt_n": 8,
                "prompt_ms": 30.958,
                "predicted_n": 7,
                "predicted_ms": 661.064,
            },
        }),
    ] {
        apply_event(&mut state, &event, &mut |_| {}).expect("llama.cpp compact event");
    }
    let state = state
        .validate_compaction()
        .expect("complete llama.cpp compact response");

    assert_eq!(state.text, "summary");
    let usage = state.usage().expect("llama.cpp usage");
    assert_eq!(usage.prompt_sent_tokens, 11);
    assert_eq!(usage.prompt_cached_tokens, 3);
    assert_eq!(usage.response_received_tokens, 7);
}

/// Metadata can precede or follow completion and repeat without extending
/// semantic activity or changing the accepted narrative.
#[test]
fn compact_stream_ignores_additive_timing_metadata() {
    let mut before_stop =
        StreamState::new_for_attempt(CacheUsageCompat::None, Some(tau_proto::ByteCount::new(64)));
    apply_event(
        &mut before_stop,
        &serde_json::json!({
            "choices": [],
            "usage": {},
            "timings": {},
        }),
        &mut |_| {},
    )
    .expect("pre-stop metadata");
    assert_eq!(before_stop.semantic_progress, SemanticProgress::None);

    for event in [
        serde_json::json!({
            "choices": [],
            "usage": {},
            "timings": "not metadata",
        }),
        serde_json::json!({
            "choices": [],
            "usage": {},
            "timings": {},
            "unrelated": true,
        }),
    ] {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(64)),
        );
        apply_event(
            &mut state,
            &serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": "summary"},
                    "finish_reason": "stop",
                }],
            }),
            &mut |_| {},
        )
        .expect("required compact stop");
        let progress = state.semantic_progress_generation;
        for _ in 0..3 {
            apply_event(&mut state, &event, &mut |_| {}).expect("metadata");
            assert_eq!(state.semantic_progress_generation, progress);
        }
        assert_eq!(
            state.validate_compaction().expect("summary").text,
            "summary"
        );
    }
}

/// One Chat Completions event may carry every reasoning alias for the same
/// bytes, so ordinary streaming retains the first alias only.
#[test]
fn ordinary_stream_deduplicates_all_identical_reasoning_aliases() {
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "reasoning_content": "same",
                    "reasoning": "same",
                    "thinking": "same",
                }
            }]
        }),
        &mut |_| {},
    )
    .expect("ordinary aliased reasoning event");

    assert_eq!(state.thinking, "same");
    assert_eq!(
        state.output_items(),
        vec![reasoning_text_context_item("same").expect("reasoning")]
    );
}

/// Every pair of aliases, including the non-adjacent outer pair, must retain
/// one byte-exact reasoning delta from an ordinary stream event.
#[test]
fn ordinary_stream_deduplicates_pairwise_reasoning_aliases() {
    for (delta, expected) in [
        (
            serde_json::json!({"reasoning_content": "pair", "reasoning": "pair"}),
            "pair",
        ),
        (
            serde_json::json!({"reasoning": "pair", "thinking": "pair"}),
            "pair",
        ),
        (
            serde_json::json!({
                "reasoning_content": "first",
                "reasoning": "second",
                "thinking": "first",
            }),
            "firstsecond",
        ),
    ] {
        let mut state = StreamState::new();
        apply_event(
            &mut state,
            &serde_json::json!({"choices": [{"delta": delta}]}),
            &mut |_| {},
        )
        .expect("ordinary aliased reasoning event");

        assert_eq!(state.thinking, expected);
    }
}

/// Different reasoning aliases remain append deltas in compatibility order,
/// rather than applying a precedence or drop policy.
#[test]
fn ordinary_stream_preserves_distinct_reasoning_alias_order() {
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "reasoning_content": "A",
                    "reasoning": "B",
                    "thinking": "C",
                }
            }]
        }),
        &mut |_| {},
    )
    .expect("ordinary distinct reasoning event");

    assert_eq!(state.thinking, "ABC");
}

/// Reasoning-alias deduplication leaves visible content and its independent
/// ordinary-stream accumulation unchanged.
#[test]
fn ordinary_stream_preserves_content_alongside_deduplicated_reasoning_aliases() {
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "reasoning_content": "plan",
                    "thinking": "plan",
                    "content": "answer",
                }
            }]
        }),
        &mut |_| {},
    )
    .expect("ordinary content and reasoning event");

    assert_eq!(state.thinking, "plan");
    assert_eq!(state.text, "answer");
}

/// Standalone local-summary validation keeps its exact shape and per-channel
/// bounds while accepting one reasoning value repeated through all aliases.
#[test]
fn compact_stream_deduplicates_identical_reasoning_aliases_within_event() {
    let mut state =
        StreamState::new_for_attempt(CacheUsageCompat::None, Some(tau_proto::ByteCount::new(4)));
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "reasoning_content": "plan",
                    "reasoning": "plan",
                    "thinking": "plan",
                    "content": "done",
                },
                "finish_reason": "stop",
            }]
        }),
        &mut |_| {},
    )
    .expect("bounded standalone alias event");
    let state = state
        .validate_compaction()
        .expect("valid standalone response");

    assert_eq!(
        state.output_items(),
        vec![
            reasoning_text_context_item("plan").expect("reasoning"),
            assistant_text_item("done"),
        ]
    );
}

/// Alias equality is scoped to one provider event, so a later event carrying
/// the same bytes remains an accepted reasoning append delta.
#[test]
fn ordinary_stream_does_not_deduplicate_reasoning_across_events() {
    let mut state = StreamState::new();
    for event in [
        serde_json::json!({"choices": [{"delta": {"reasoning_content": "again"}}]}),
        serde_json::json!({"choices": [{"delta": {"thinking": "again"}}]}),
    ] {
        apply_event(&mut state, &event, &mut |_| {}).expect("ordinary reasoning event");
    }

    assert_eq!(state.thinking, "againagain");
}

/// Known tool calls, errors, and mixed semantic events must fail
/// before ordinary compatibility parsing can discard or normalize them.
#[test]
fn compact_stream_rejects_tool_opaque_and_mixed_output() {
    for event in [
        serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"name": "shell"}}]}
            }]
        }),
        serde_json::json!({
            "choices": [
                {"index": 0, "delta": {"content": "one"}},
                {"index": 1, "delta": {"content": "two"}}
            ]
        }),
        serde_json::json!({
            "choices": [{"index": 1, "delta": {"content": "wrong choice"}}]
        }),
        serde_json::json!({
            "error": {"code": "server_error"},
            "choices": [{"index": 0, "delta": {"content": "partial"}}]
        }),
        serde_json::json!({
            "error": {"code": "server_error"},
            "choices": [{"index": 0, "message": {"content": "partial"}}]
        }),
        serde_json::json!({
            "error": {"code": "server_error"},
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": {"bad": true},
                "native_finish_reason": 7,
                "error": ["bad"]
            }]
        }),
    ] {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(64)),
        );
        assert!(matches!(
            apply_event(&mut state, &event, &mut |_| {}),
            Err(LlmError::InvalidCompaction(_))
        ));
    }
}

/// Unknown metadata has no semantic authority in either inference or summary.
#[test]
fn compact_only_opaque_rejection_preserves_ordinary_compatibility() {
    let event = serde_json::json!({"provider_item": {"opaque": true}});
    let mut ordinary = StreamState::new();
    apply_event(&mut ordinary, &event, &mut |_| {}).expect("ordinary parser ignores unknown field");
    assert!(ordinary.output_items().is_empty());
    assert_eq!(ordinary.semantic_progress, SemanticProgress::None);

    let mut compact =
        StreamState::new_for_attempt(CacheUsageCompat::None, Some(tau_proto::ByteCount::new(64)));
    apply_event(&mut compact, &event, &mut |_| {}).expect("summary ignores unknown");
    assert!(compact.output_items().is_empty());
    assert_eq!(compact.semantic_progress, SemanticProgress::None);
    assert!(
        compact.validate_compaction().is_err(),
        "unknown output is not a summary"
    );
}

/// Compact rejection must not suppress the existing transient progress
/// callback; the separately approved extension-publication change owns that
/// boundary.
#[test]
fn compact_rejection_preserves_ordinary_transient_progress_callback() {
    let mut state =
        StreamState::new_for_attempt(CacheUsageCompat::None, Some(tau_proto::ByteCount::new(64)));
    let mut observed = SemanticProgress::None;
    let result = apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "content": "tentative",
                    "tool_calls": [{
                        "index": 0,
                        "function": {"name": "shell", "arguments": "{}"}
                    }]
                }
            }]
        }),
        &mut |state| observed = state.semantic_progress,
    );
    assert!(matches!(result, Err(LlmError::InvalidCompaction(_))));
    assert_eq!(observed, SemanticProgress::Parsed);
}

/// A failed standalone SSE attempt reports field shapes without requiring
/// wire capture or exposing any provider content in the terminal diagnostic.
#[test]
fn compact_sse_rejection_reports_only_unsupported_field_shapes() {
    let mut created = prompt();
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    let mut configured = provider();
    let model = configured.models[0].clone();
    let network = tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None);
    for (delta, expected) in [
        (
            serde_json::json!({"tool_calls": [], "function_call": {}, "refusal": ""}),
            "tool_calls (array, 0 items); function_call (object, 0 keys); refusal (string, 0 bytes)",
        ),
        (
            serde_json::json!({
                "content": "private narrative",
                "reasoning_content": "private reasoning",
                "tool_calls": [{
                    "index": 0,
                    "function": {"name": "private tool", "arguments": "private args"}
                }],
                "function_call": {"private key": "private value"},
                "refusal": "秘密"
            }),
            "tool_calls (array, 1 items); function_call (object, 1 keys); refusal (string, 6 bytes)",
        ),
        (
            serde_json::json!({"tool_calls": false, "function_call": null, "refusal": 42}),
            "tool_calls (boolean); refusal (number)",
        ),
    ] {
        let event = serde_json::json!({
            "choices": [{"index": 0, "delta": delta, "finish_reason": "stop"}]
        });
        let server = spawn_sse_server(format!("data: {event}\n\ndata: [DONE]\n\n"));
        configured.base_url = format!("http://{}/v1", server.address());
        let mut resolved = resolved_provider(&configured);
        resolved.local_summary_compaction = LocalSummaryCompactionConfig::default_for(8192);
        let outcome = run_attempt(
            &created,
            &resolved,
            &model,
            false,
            &mut |_| {},
            &mut || false,
            &network,
        );
        server.finish();

        let AttemptOutcome::Terminal(failure) = outcome else {
            panic!("invalid compact shape must terminalize");
        };
        assert_eq!(
            failure.failure_kind,
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        );
        assert_eq!(failure.stop_reason, ProviderStopReason::Error);
        assert_eq!(
            failure.message,
            format!(
                "LLM error: summary compactor returned unsupported semantic output: {expected}"
            )
        );
    }
}

/// Missing, duplicated, wrong, and non-final terminals must not turn
/// parser-compatible partial output into a successful compact response.
#[test]
fn compact_stream_requires_one_final_stop_terminal() {
    let cases = [
        vec![serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": "unterminated"}}]
        })],
        vec![serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"content": "truncated"},
                "finish_reason": "content_filter"
            }]
        })],
        vec![
            serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": "first"},
                    "finish_reason": "stop"
                }]
            }),
            serde_json::json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
            }),
        ],
        vec![
            serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": "early"},
                    "finish_reason": "stop"
                }]
            }),
            serde_json::json!({
                "choices": [{"index": 0, "delta": {"content": "late"}}]
            }),
        ],
    ];
    for events in cases {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(64)),
        );
        let mut rejected = false;
        for event in events {
            if matches!(
                apply_event(&mut state, &event, &mut |_| {}),
                Err(LlmError::InvalidCompaction(_))
            ) {
                rejected = true;
                break;
            }
        }
        if !rejected {
            rejected = matches!(
                state.validate_compaction(),
                Err(LlmError::InvalidCompaction(_))
            );
        }
        assert!(rejected, "invalid compact terminal shape must reject");
    }
}

/// Length terminals retain private reasoning and prose, including an empty
/// output hit; request replay keeps two attempts separated by exact steers,
/// accepting historical unknown clocks and validating live timed steers.
#[test]
fn local_summary_length_replay_preserves_attempt_boundaries() {
    let mut empty = StreamState::new_for_attempt(
        CacheUsageCompat::None,
        Some(tau_proto::ByteCount::new(1024)),
    );
    apply_event(
        &mut empty,
        &serde_json::json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]
        }),
        &mut |_| {},
    )
    .expect("empty length event");
    let empty = empty
        .validate_compaction()
        .expect("empty hit remains observable");
    assert_eq!(empty.stop_reason(), ProviderStopReason::Length);
    assert!(empty.output_items().is_empty());
    let mut created = prompt();
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    let mut config = resolved_provider(&provider());
    config.local_summary_compaction = LocalSummaryCompactionConfig::default_for(8192);
    for (text, reasoning) in [("first-", "reason-one"), ("second", "reason-two")] {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(1024)),
        );
        apply_event(&mut state, &serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": text, "reasoning_content": reasoning}, "finish_reason": "length"}]
        }), &mut |_| {}).expect("length event");
        state = state.validate_compaction().expect("provisional output");
        assert_eq!(state.stop_reason(), ProviderStopReason::Length);
        created
            .local_summary_continuation
            .push(tau_proto::LocalSummaryContinuationStep {
                recorded_at: tau_proto::UnixMicros::default(),
                response: tau_proto::AssistantResponseBlock {
                    provider_response_id: None,
                    backend: None,
                    output_items: state.output_items(),
                    usage: None,
                },
                steer: tau_proto::local_summary_continuation_steer(),
            });
    }
    for replay in [
        ReasoningReplay::ReasoningContent,
        ReasoningReplay::Reasoning,
        ReasoningReplay::Both,
    ] {
        config.compat.reasoning_replay = replay;
        let request = try_build_request(&config, &provider().models[0], &created)
            .expect("continuation request");
        let suffix = &request.messages[request.messages.len() - 4..];
        assert_eq!(suffix[0]["content"], "first-");
        assert_eq!(suffix[2]["content"], "second");
        for (index, reasoning) in [(0, "reason-one"), (2, "reason-two")] {
            for (field, enabled) in [
                ("reasoning_content", replay != ReasoningReplay::Reasoning),
                ("reasoning", replay != ReasoningReplay::ReasoningContent),
            ] {
                if enabled {
                    assert_eq!(suffix[index][field], reasoning);
                } else {
                    assert!(suffix[index].get(field).is_none());
                }
            }
        }
        assert_eq!(suffix[1], suffix[3]);
        assert!(
            suffix[1]["content"]
                .as_str()
                .expect("steer")
                .contains(tau_proto::LOCAL_SUMMARY_CONTINUATION_INSTRUCTION)
        );
    }
    for (step, (time, wire_stamp)) in created.local_summary_continuation.iter_mut().zip([
        (1_704_067_199_999_999, "23:59:59Z"),
        (1_704_067_200_123_456, "00:00:00Z"),
    ]) {
        step.recorded_at = tau_proto::UnixMicros::new(time);
        step.steer = tau_proto::local_summary_continuation_steer_at(step.recorded_at);
        let wire_steer = format!(
            "<summary_continuation time=\"{wire_stamp}\">\n{}\n</summary_continuation>",
            tau_proto::LOCAL_SUMMARY_CONTINUATION_INSTRUCTION
        );
        let [tau_proto::ContextItem::Message(message)] = step.steer.items.as_slice() else {
            panic!("expected one wire steer message")
        };
        assert_eq!(
            message.content,
            [tau_proto::ContentPart::Text { text: wire_steer }]
        );
    }
    let request =
        try_build_request(&config, &provider().models[0], &created).expect("timed continuation");
    let suffix = &request.messages[request.messages.len() - 4..];
    for (index, model_stamp) in [(1, "2023-12-31T23:59:59Z"), (3, "2024-01-01T00:00:00Z")] {
        assert!(
            suffix[index]["content"]
                .as_str()
                .expect("timed steer")
                .starts_with(&format!("<summary_continuation time=\"{model_stamp}\">"))
        );
    }
    created.local_summary_continuation[0].recorded_at = tau_proto::UnixMicros::new(1);
    assert!(matches!(
        try_build_request(&config, &provider().models[0], &created),
        Err(LlmError::InvalidCompaction(_))
    ));
}

/// An unterminated provider stream must retain the malformed-output diagnostic
/// rather than being mislabeled as missing local-summary configuration.
#[test]
fn compact_stream_missing_stop_is_not_a_configuration_error() {
    let mut state =
        StreamState::new_for_attempt(CacheUsageCompat::None, Some(tau_proto::ByteCount::new(64)));
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": "unterminated"}}]
        }),
        &mut |_| {},
    )
    .expect("unterminated semantic output remains provisionally valid");

    let error = match state.validate_compaction() {
        Err(error) => error,
        Ok(_) => panic!("unterminated compact response must reject"),
    };
    let LlmError::InvalidCompaction(message) = error else {
        panic!("expected compact-shape rejection, got {error:?}");
    };
    assert_eq!(
        message,
        "summary compactor did not produce the required stop terminal"
    );
}

/// Narrative and reasoning consume separate compact byte budgets, and either
/// oversized channel rejects before the event mutates semantic output.
#[test]
fn compact_stream_bounds_narrative_and_reasoning_separately() {
    for delta in [
        serde_json::json!({"content": "12345"}),
        serde_json::json!({"reasoning_content": "12345", "content": "ok"}),
    ] {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(4)),
        );
        let error = apply_event(
            &mut state,
            &serde_json::json!({
                "choices": [{"index": 0, "delta": delta, "finish_reason": "stop"}]
            }),
            &mut |_| {},
        )
        .expect_err("oversized semantic channel must reject incrementally");
        assert!(matches!(error, LlmError::InvalidCompaction(_)));
        assert!(state.text.is_empty());
        assert!(state.thinking.is_empty());
        assert!(state.output_items.is_empty());
    }
}

/// Standalone local compaction must use the ordinary durable provider
/// diagnostics policy.
#[test]
fn local_summary_compaction_uses_ordinary_request_debug_capture() {
    let mut created = prompt();
    assert!(debug_capture_enabled_for_prompt(&created, true));
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    assert!(debug_capture_enabled_for_prompt(&created, true));
    assert!(!debug_capture_enabled_for_prompt(&created, false));
}

/// Standalone compaction must accept the exact narrative byte limit, then
/// reject one additional byte before mutating either narrative projection.
#[test]
fn compact_narrative_limit_precedes_semantic_accumulation() {
    let limit = 15;
    let mut state = StreamState::new_for_attempt(
        CacheUsageCompat::None,
        Some(tau_proto::ByteCount::new(limit as u64)),
    );

    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": "exact-narrative"}}]
        }),
        &mut |_| {},
    )
    .expect("exact narrative limit must remain accepted");
    let error = apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": "y"}}]
        }),
        &mut |_| {},
    )
    .expect_err("limit plus one must be rejected");

    assert!(matches!(error, LlmError::InvalidCompaction(_)));
    assert_eq!(state.text.len(), limit);
    assert_eq!(
        state
            .output_items
            .iter()
            .filter_map(|item| match item {
                OutputItemAccumulator::Message(text) => Some(text.len()),
                _ => None,
            })
            .sum::<usize>(),
        limit
    );
}

/// Retained fragments consume each channel before dispatch, including
/// when an operator lowers the configured limit between attempts.
#[test]
fn local_summary_residual_limits_apply_before_dispatch_and_on_first_delta() {
    let mut created = prompt();
    created.operation = tau_proto::PromptOperation::StandaloneCompaction;
    created
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    let mut config = resolved_provider(&provider());
    for (text, reasoning, field, other) in [
        ("éé", "a", "content", "reasoning_content"),
        ("a", "éé", "reasoning_content", "content"),
    ] {
        let mut state = StreamState::new_for_attempt(
            CacheUsageCompat::None,
            Some(tau_proto::ByteCount::new(8)),
        );
        apply_event(&mut state, &serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": text, "reasoning_content": reasoning}, "finish_reason": "length"}]
        }), &mut |_| {}).expect("length");
        created.local_summary_continuation = vec![tau_proto::LocalSummaryContinuationStep {
            recorded_at: Default::default(),
            response: tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: state.output_items(),
                usage: None,
            },
            steer: tau_proto::local_summary_continuation_steer(),
        }];
        config.local_summary_compaction =
            LocalSummaryCompactionConfig::with_overrides(8192, None, NonZeroU64::new(3))
                .expect("config");
        assert!(matches!(
            try_build_request(&config, &provider().models[0], &created),
            Err(LlmError::InvalidCompaction(_))
        ));
        config.local_summary_compaction =
            LocalSummaryCompactionConfig::with_overrides(8192, None, NonZeroU64::new(4))
                .expect("config");
        let request =
            try_build_request(&config, &provider().models[0], &created).expect("exact cap");
        let fresh =
            || StreamState::with_remaining_output(CacheUsageCompat::None, request.remaining_output);
        let mut empty = fresh();
        apply_event(
            &mut empty,
            &serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            &mut |_| {},
        )
        .expect("empty final");
        empty.validate_compaction().expect("empty at cap");
        let mut state = fresh();
        apply_event(
            &mut state,
            &serde_json::json!({"choices":[{"index":0,"delta":{(other):"abc"}}]}),
            &mut |_| {},
        )
        .expect("independent budget");
        assert!(
            apply_event(
                &mut state,
                &serde_json::json!({"choices":[{"index":0,"delta":{(field):"x"}}]}),
                &mut |_| {}
            )
            .is_err()
        );
        assert_eq!(state.text.len() + state.thinking.len(), 3);
    }
}

/// Standalone compaction must account reasoning independently from narrative,
/// accepting its exact limit and rejecting the next byte before accumulation.
#[test]
fn compact_reasoning_limit_precedes_semantic_accumulation() {
    let limit = 15;
    let mut state = StreamState::new_for_attempt(
        CacheUsageCompat::None,
        Some(tau_proto::ByteCount::new(limit as u64)),
    );
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": "narrative"}}]
        }),
        &mut |_| {},
    )
    .expect("narrative uses an independent budget");
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"index": 0, "delta": {"reasoning_content": "exact-reasoning"}}]
        }),
        &mut |_| {},
    )
    .expect("exact reasoning limit must remain accepted");
    let error = apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"index": 0, "delta": {"reasoning_content": "s"}}]
        }),
        &mut |_| {},
    )
    .expect_err("reasoning limit plus one must be rejected");

    assert!(matches!(error, LlmError::InvalidCompaction(_)));
    assert_eq!(state.text, "narrative");
    assert_eq!(state.thinking.len(), limit);
    assert_eq!(
        state
            .output_items
            .iter()
            .filter_map(|item| match item {
                OutputItemAccumulator::Reasoning(text) => Some(text.len()),
                _ => None,
            })
            .sum::<usize>(),
        limit
    );
}

/// Ordinary inference has no compact semantic budget and must retain its
/// existing response-level bound rather than inheriting the summary limit.
#[test]
fn ordinary_inference_does_not_apply_compact_semantic_limits() {
    let oversized = 16;
    let mut state = StreamState::new();

    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"index": 0, "delta": {
                "content": "ordinary-message",
                "reasoning_content": "ordinary-thought"
            }}]
        }),
        &mut |_| {},
    )
    .expect("ordinary reasoning remains governed by the response limit");

    assert_eq!(state.text.len(), oversized);
    assert_eq!(state.thinking.len(), oversized);
}

/// The configured raw narrative limit cannot exceed the harness's fixed
/// composite-checkpoint memory and persistence budget.
#[test]
fn local_summary_compaction_rejects_output_bytes_above_harness_narrative_cap() {
    let context = NonZeroU64::new(1_000_000).expect("positive");
    let output_tokens = NonZeroU32::new(1).expect("positive");
    let exact =
        NonZeroU64::new(tau_proto::LOCAL_COMPACTION_NARRATIVE_MAX_BYTES as u64).expect("positive");
    assert!(LocalSummaryCompactionConfig::new(context, output_tokens, exact).is_ok());
    let over = NonZeroU64::new(exact.get() + 1).expect("positive");
    assert!(LocalSummaryCompactionConfig::new(context, output_tokens, over).is_err());
}

/// Ensures request emission depends only on wire compatibility and tool
/// presence: both booleans are independently represented in the 2x2 matrix.
#[test]
fn parallel_tool_request_field_follows_compatibility_and_tool_presence() {
    for (compatibility, has_tools, expected) in [
        (false, false, None),
        (false, true, None),
        (true, false, None),
        (true, true, Some(true)),
    ] {
        let mut provider = provider();
        provider.compat.parallel_tool_calls = compatibility;
        let mut created = prompt();
        if has_tools {
            created.tools.push(tau_proto::ToolDefinition {
                name: tau_proto::ToolName::new("lookup"),
                model_visible_name: None,
                description: Some("lookup".to_owned()),
                parameters: Some(serde_json::json!({"type": "object"})),
                format: None,
                tool_type: ToolType::Function,
            });
        }
        let request = build_request(&resolved_provider(&provider), &provider.models[0], &created);
        assert_eq!(
            request.parallel_tool_calls, expected,
            "compatibility={compatibility}, has_tools={has_tools}"
        );
    }
}

/// Text-only routes omit all tool fields with both ordinary automatic choice
/// and the disabled choice used by harness text prompts and local summaries.
#[test]
fn text_only_request_omits_tool_fields_for_both_choices() {
    let mut provider = provider();
    provider.compat.tool_choice = false;
    provider.compat.parallel_tool_calls = false;
    let config = resolved_provider(&provider);
    for choice in [ToolChoice::Auto, ToolChoice::None] {
        let mut created = prompt();
        created.tools.clear();
        created.tool_choice = choice;
        let request = build_request(&config, &provider.models[0], &created);
        let body = serde_json::to_value(request).expect("text request");
        for key in ["tools", "tool_choice", "parallel_tool_calls"] {
            assert!(body.get(key).is_none(), "{key} must be absent");
        }
    }
}

/// Routes without native `tool_choice` keep automatic tools enabled by the
/// documented default, while `None` removes the tools that could permit a call.
#[test]
fn omitted_tool_choice_preserves_auto_and_enforces_none() {
    let mut provider = provider();
    provider.compat.tool_choice = false;
    provider.compat.parallel_tool_calls = true;
    let config = resolved_provider(&provider);
    let model = &provider.models[0];
    let mut created = prompt();
    created.tools.push(tau_proto::ToolDefinition {
        name: tau_proto::ToolName::new("lookup"),
        model_visible_name: None,
        description: Some("lookup".to_owned()),
        parameters: Some(serde_json::json!({"type": "object"})),
        format: None,
        tool_type: ToolType::Function,
    });

    let automatic = build_request(&config, model, &created);
    assert_eq!(automatic.tools.len(), 1);
    assert_eq!(automatic.tool_choice, None);
    assert_eq!(automatic.parallel_tool_calls, Some(true));
    assert!(
        serde_json::to_value(&automatic)
            .expect("request JSON")
            .get("provider")
            .is_none(),
        "optional tool controls must not force OpenRouter require_parameters"
    );

    created.tool_choice = ToolChoice::None;
    let disabled = build_request(&config, model, &created);
    assert!(disabled.tools.is_empty());
    assert_eq!(disabled.tool_choice, None);
    assert_eq!(disabled.parallel_tool_calls, None);
}
#[test]
fn reasoning_content_is_persisted_and_replayed_with_tool_call() {
    // Local reasoning Chat Completions servers may require the assistant's
    // reasoning_content to be replayed on the assistant tool-call message that
    // precedes tool results. Dropping it can break tool-call continuation after
    // the tool response is appended.
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": { "reasoning_content": "need current date" },
                "finish_reason": null
            }]
        }),
        &mut |_| {},
    )
    .expect("stream event should apply");
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-1",
                        "type": "function",
                        "function": { "name": "shell", "arguments": "{\"command\":\"date\"}" }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        &mut |_| {},
    )
    .expect("stream event should apply");
    let items = state.output_items();
    assert!(matches!(items[0], ContextItem::ReasoningText(_)));
    assert!(matches!(items[1], ContextItem::ToolCall(_)));

    let mut replay = prompt();
    replay.context = tau_proto::PromptContext {
        blocks: vec![tau_proto::ContextBlock::AssistantResponse(
            tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: items,
                usage: None,
            },
        )],
    };
    let provider = provider();
    let request = build_request(&resolved_provider(&provider), &provider.models[0], &replay);
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(json["messages"][0]["role"], "assistant");
    assert_eq!(
        json["messages"][0]["reasoning_content"],
        "need current date"
    );
    assert_eq!(
        json["messages"][0]["tool_calls"][0]["function"]["name"],
        "shell"
    );

    let mut qwen_provider = provider;
    qwen_provider.compat.reasoning_replay = ReasoningReplay::Both;
    let request = build_request(
        &resolved_provider(&qwen_provider),
        &qwen_provider.models[0],
        &replay,
    );
    let json = serde_json::to_value(request).expect("Qwen request json");
    assert_eq!(
        json["messages"][0]["reasoning_content"],
        "need current date"
    );
    assert_eq!(json["messages"][0]["reasoning"], "need current date");
}

/// Ensures Chat Completions preserves provider-wire function-call argument JSON
/// through parsing and replay so cache identity is not changed by
/// reserialization.
#[test]
fn tool_call_replay_preserves_raw_function_arguments_json() {
    let raw_arguments = "{ \"z\" : 1, \"a\" : [2, 3] }";
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-raw",
                        "type": "function",
                        "function": { "name": "shell", "arguments": raw_arguments }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        &mut |_| {},
    )
    .expect("stream event should apply");

    let items = state.output_items();
    let ContextItem::ToolCall(call) = &items[0] else {
        panic!("expected persisted tool call");
    };
    assert_eq!(call.raw_arguments_json.as_deref(), Some(raw_arguments));

    let mut replay = prompt();
    replay.context = tau_proto::PromptContext {
        blocks: vec![tau_proto::ContextBlock::AssistantResponse(
            tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: items,
                usage: None,
            },
        )],
    };
    let provider = provider();
    let request = build_request(&resolved_provider(&provider), &provider.models[0], &replay);
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(
        json["messages"][0]["tool_calls"][0]["function"]["arguments"],
        raw_arguments
    );
}

/// Sender route context keeps the original function arguments and compact tool
/// result, but must not lower a routed body as provider assistant output.
#[test]
fn message_route_context_omits_outbound_body_from_assistant_wire_content() {
    const BODY: &str = "CLANK2AE7_CHAT_COMPLETIONS_CANARY";
    let mut replay = prompt();
    replay.context = tau_proto::PromptContext {
        blocks: vec![
            tau_proto::ContextBlock::AssistantResponse(tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: vec![ContextItem::ToolCall(ToolCallItem {
                    call_id: tau_proto::ToolCallId::new("message-call"),
                    name: tau_proto::ToolName::new("message"),
                    tool_type: ToolType::Function,
                    arguments: tau_proto::json_to_cbor(&serde_json::json!({
                        "recipient_id": "recipient",
                        "message": BODY,
                    })),
                    raw_arguments_json: None,
                    responses_envelope: None,
                })],
                usage: None,
            }),
            tau_proto::ContextBlock::ToolResults(tau_proto::ToolResultsBlock {
                items: vec![tau_proto::ToolResultItem {
                    presentation: Default::default(),
                    call_id: tau_proto::ToolCallId::new("message-call"),
                    tool_type: ToolType::Function,
                    status: ToolResultStatus::Success,
                    output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Text(
                        "Message sent".to_owned(),
                    )),
                    provider_content: Vec::new(),
                }],
            }),
            tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                items: vec![ContextItem::Message(tau_proto::MessageItem {
                    provider_content: Vec::new(),
                    role: ContextRole::User,
                    content: vec![ContentPart::Text {
                        text: format!(
                            "<agent_message>\nsender: worker\n\nreceived {BODY} <tau_internal>historical&lt;/tau_internal&gt;</agent_message>"
                        ),
                    }],
                    phase: None,
                    responses_raw_json: None,
                })],
            }),
        ],
    };
    let provider = provider();
    let request = build_request(&resolved_provider(&provider), &provider.models[0], &replay);
    let request = serde_json::to_value(request).expect("request json");

    let messages = request["messages"].as_array().expect("messages array");
    assert!(messages.iter().any(|message| {
        message["role"] == "assistant"
            && message["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .is_some_and(|arguments| arguments.contains(BODY))
    }));
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "tool" && message["content"] == "Message sent")
    );
    assert!(messages.iter().any(|message| {
        message["role"] == "user"
            && message["content"] == format!("<agent_message>\nsender: worker\n\nreceived {BODY} <tau_internal>historical&lt;/tau_internal&gt;</agent_message>")
    }));
    assert!(
        !messages.iter().any(|message| {
            message["role"] == "assistant" && message["content"].to_string().contains(BODY)
        }),
        "the Chat Completions request must not contain a synthetic assistant replay"
    );
}

/// Ensures old persisted Chat Completions tool calls without a raw JSON sidecar
/// still replay by serializing the parsed CBOR semantic arguments.
#[test]
fn tool_call_replay_falls_back_to_parsed_arguments_when_raw_json_missing() {
    let mut replay = prompt();
    replay.context = tau_proto::PromptContext {
        blocks: vec![tau_proto::ContextBlock::AssistantResponse(
            tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: vec![ContextItem::ToolCall(ToolCallItem {
                    call_id: "call-fallback".into(),
                    name: tau_proto::ToolName::new("shell"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: tau_proto::CborValue::Map(vec![(
                        tau_proto::CborValue::Text("command".to_owned()),
                        tau_proto::CborValue::Text("date".to_owned()),
                    )]),
                    raw_arguments_json: None,
                    responses_envelope: None,
                })],
                usage: None,
            },
        )],
    };
    let provider = provider();
    let request = build_request(&resolved_provider(&provider), &provider.models[0], &replay);
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(
        json["messages"][0]["tool_calls"][0]["function"]["arguments"],
        "{\"command\":\"date\"}"
    );
}

#[test]
fn replay_coalesces_assistant_text_and_tool_calls_in_stream_order() {
    // A single Chat Completions assistant turn can contain reasoning, visible
    // content, and multiple tool calls. Tau stores those as ordered context
    // items, so replay must rebuild one assistant message instead of splitting
    // the content and tool calls into separate turns.
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "reasoning_content": "need two facts",
                    "content": "I'll check.",
                },
                "finish_reason": null
            }]
        }),
        &mut |_| {},
    )
    .expect("stream event should apply");
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 1,
                        "id": "call-b",
                        "type": "function",
                        "function": { "name": "grep", "arguments": "{\"pattern\":\"b\"}" }
                    }, {
                        "index": 0,
                        "id": "call-a",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{\"path\":\"a\"}" }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        &mut |_| {},
    )
    .expect("stream event should apply");
    let items = state.output_items();
    assert!(matches!(items[0], ContextItem::ReasoningText(_)));
    assert!(matches!(items[1], ContextItem::Message(_)));
    assert!(matches!(items[2], ContextItem::ToolCall(_)));
    assert!(matches!(items[3], ContextItem::ToolCall(_)));

    let mut replay = prompt();
    replay.context = tau_proto::PromptContext {
        blocks: vec![tau_proto::ContextBlock::AssistantResponse(
            tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: items,
                usage: None,
            },
        )],
    };
    let provider = provider();
    let request = build_request(&resolved_provider(&provider), &provider.models[0], &replay);
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(json["messages"].as_array().expect("messages").len(), 1);
    assert_eq!(json["messages"][0]["role"], "assistant");
    assert_eq!(json["messages"][0]["content"], "I'll check.");
    assert_eq!(json["messages"][0]["reasoning_content"], "need two facts");
    assert_eq!(json["messages"][0]["tool_calls"][0]["id"], "call-b");
    assert_eq!(json["messages"][0]["tool_calls"][1]["id"], "call-a");
}

#[test]
fn think_tags_are_persisted_as_reasoning_content() {
    // Some local servers expose reasoning inside content with <think> tags
    // instead of a dedicated reasoning_content delta. Preserve the hidden text
    // for replay while keeping it out of visible assistant content.
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": { "content": "<think>secret plan</think>visible" },
                "finish_reason": "stop"
            }]
        }),
        &mut |_| {},
    )
    .expect("stream event should apply");
    let items = state.output_items();
    assert!(matches!(items[0], ContextItem::ReasoningText(_)));
    let ContextItem::Message(message) = &items[1] else {
        panic!("expected visible assistant message");
    };
    assert!(matches!(
        &message.content[0],
        ContentPart::Text { text } if text == "visible"
    ));
}
#[test]
fn chat_request_sets_default_max_tokens_for_generic_providers() {
    // llama.cpp and other local Chat Completions servers can default to a tiny
    // output cap when clients omit max_tokens. Generic profiles should send a
    // Tau cap explicitly so tool-heavy turns do not stop after a preamble.
    let mut provider = provider();
    provider.compat.max_completion_tokens = false;
    let request = build_request(
        &resolved_provider(&provider),
        &provider.models[0],
        &prompt(),
    );
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(json["max_tokens"], DEFAULT_MAX_OUTPUT_TOKENS);
    assert!(json.get("max_completion_tokens").is_none());
}

#[test]
fn chat_request_sends_slashy_model_ids_unchanged() {
    // Provider-native model ids can contain `/`; Tau's provider namespace is
    // separated at the `ModelId` layer, not in the Chat Completions request.
    let mut provider = provider();
    provider.models[0].id = ModelName::new("anthropic/claude-sonnet-4");
    let request = build_request(
        &resolved_provider(&provider),
        &provider.models[0],
        &prompt(),
    );
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(json["model"], "anthropic/claude-sonnet-4");
}

#[test]
fn chat_request_uses_max_completion_tokens_when_enabled() {
    // OpenAI-compatible reasoning models can reject the legacy max_tokens name.
    // The existing compatibility switch now selects the modern wire field for
    // the same Tau-owned output cap.
    let provider = provider();
    let request = build_request(
        &resolved_provider(&provider),
        &provider.models[0],
        &prompt(),
    );
    let json = serde_json::to_value(request).expect("request json");

    assert_eq!(json["max_completion_tokens"], DEFAULT_MAX_OUTPUT_TOKENS);
    assert!(json.get("max_tokens").is_none());
}

/// Qwen3.8 accepts literal `xhigh`, unlike OpenAI-compatible routes that fold
/// extended Tau effort levels to `high`; each configured Qwen level must retain
/// its exact wire spelling.
#[test]
fn qwen_reasoning_efforts_use_literal_wire_spellings() {
    let mut provider = provider();
    provider.compat.reasoning_effort = Some(ReasoningEffortWire::Literal);
    for (effort, expected) in [
        (tau_proto::NativeReasoningEffort::Low, "low"),
        (tau_proto::NativeReasoningEffort::Medium, "medium"),
        (tau_proto::NativeReasoningEffort::XHigh, "xhigh"),
    ] {
        let mut prompt = prompt();
        prompt.model_params.effort = tau_proto::ReasoningSelection::native(effort);
        let request = build_request(&resolved_provider(&provider), &provider.models[0], &prompt);
        let json = serde_json::to_value(request).expect("request json");
        assert_eq!(json["reasoning_effort"], expected);
    }
}

/// Qwen non-thinking is a template choice rather than an `off`
/// `reasoning_effort`; the profile must pass `enable_thinking: false` without
/// publishing or sending an unsupported effort value.
#[test]
fn qwen_non_thinking_uses_template_switch_without_reasoning_effort() {
    let mut provider = provider();
    provider.compat.reasoning_effort = None;
    provider.extra_body.insert(
        "chat_template_kwargs".to_owned(),
        serde_json::json!({"enable_thinking": false}),
    );
    provider
        .extra_body
        .insert("temperature".to_owned(), serde_json::json!(0.7));
    provider
        .extra_body
        .insert("top_p".to_owned(), serde_json::json!(0.8));
    provider
        .extra_body
        .insert("top_k".to_owned(), serde_json::json!(20));
    provider
        .extra_body
        .insert("min_p".to_owned(), serde_json::json!(0.0));

    let request = build_request(
        &resolved_provider(&provider),
        &provider.models[0],
        &prompt(),
    );
    let json = serde_json::to_value(request).expect("request json");
    assert!(json.get("reasoning_effort").is_none());
    assert_eq!(
        json["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": false})
    );
    assert_eq!(json["temperature"], 0.7);
    assert_eq!(json["top_p"], 0.8);
    assert_eq!(json["top_k"], 20);
    assert_eq!(json["min_p"], 0.0);
}

/// Qwen's checked-in template permits system authority only before all ordinary
/// transcript messages. Scoped instructions must retain order using an
/// enveloped user fallback rather than being hoisted or silently discarded.
#[test]
fn qwen_single_system_compat_falls_back_without_hoisting_authority() {
    for role in [ContextRole::System, ContextRole::Developer] {
        let mut provider = provider();
        provider.compat.single_initial_system_message = true;
        let mut prompt = prompt();
        prompt.system_prompt = "leading authority".to_owned();
        let tau_proto::ContextBlock::UserInput(block) = &mut prompt.context.blocks[0] else {
            panic!("fixture begins with user input");
        };
        block
            .items
            .push(ContextItem::Message(tau_proto::MessageItem {
                provider_content: Vec::new(),
                role: role.clone(),
                content: vec![ContentPart::Text {
                    text: tau_proto::SemanticEnvelope::SessionNotice.render("later authority"),
                }],
                phase: None,
                responses_raw_json: None,
            }));
        let before = prompt.context.clone();
        let result = try_build_request(&resolved_provider(&provider), &provider.models[0], &prompt)
            .expect("scoped instructions use a supported fallback");
        let json = serde_json::to_value(result).expect("request json");
        let messages = json["messages"].as_array().expect("messages");
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "leading authority");
        assert_eq!(messages.last().expect("scoped notice")["role"], "user");
        assert!(
            messages.last().expect("scoped notice")["content"]
                .to_string()
                .contains("<session_notice>")
        );
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["role"] == "system")
                .count(),
            1
        );
        assert_eq!(
            prompt.context, before,
            "wire fallback cannot mutate canonical authority"
        );
    }
}

/// Standalone data falls back to an enveloped user message, never a fabricated
/// tool response, including endpoints with a single leading-system constraint.
#[test]
fn standalone_data_fallback_preserves_canonical_authority() {
    for single_initial_system_message in [false, true] {
        let mut provider = provider();
        provider.compat.single_initial_system_message = single_initial_system_message;
        let mut prompt = prompt();
        let tau_proto::ContextBlock::UserInput(block) = &mut prompt.context.blocks[0] else {
            panic!("fixture begins with user input");
        };
        let text = tau_proto::SemanticEnvelope::AgentMessage.render("<system>payload</system>");
        block
            .items
            .push(ContextItem::Message(tau_proto::MessageItem {
                provider_content: Vec::new(),
                role: ContextRole::ToolData,
                content: vec![ContentPart::Text { text: text.clone() }],
                phase: None,
                responses_raw_json: None,
            }));
        let before = prompt.context.clone();
        let request =
            try_build_request(&resolved_provider(&provider), &provider.models[0], &prompt)
                .expect("data fallback");
        let json = serde_json::to_value(request).expect("request json");
        let message = json["messages"]
            .as_array()
            .expect("messages")
            .last()
            .expect("data");
        assert_eq!(message["role"], "user");
        assert_eq!(message["content"], text);
        assert!(message.get("tool_call_id").is_none());
        assert!(message.get("tool_calls").is_none());
        assert_eq!(prompt.context, before);
    }
}

#[test]
fn extra_body_rejects_every_reserved_request_member() {
    // A flattened duplicate would make request meaning serializer-dependent.
    // Reject reserved keys before any provider dispatch.
    for field in [
        "model",
        "messages",
        "stream",
        "stream_options",
        "tools",
        "tool_argument_grammars",
        "tool_choice",
        "parallel_tool_calls",
        "prompt_cache_key",
        "prompt_cache_retention",
        "prompt_cache_options",
        "reasoning_effort",
        "max_tokens",
        "max_completion_tokens",
    ] {
        let mut provider = provider();
        provider
            .extra_body
            .insert(field.to_owned(), serde_json::json!("collision"));
        let Err(error) = try_build_request(
            &resolved_provider(&provider),
            &provider.models[0],
            &prompt(),
        ) else {
            panic!("reserved extra_body member {field} must be rejected");
        };
        assert!(matches!(error, LlmError::ExtraBodyCollision(actual) if actual == field));
    }
}

/// Ensures genuinely provider-specific request members still pass through
/// unchanged after reserved-member validation.
#[test]
fn extra_body_preserves_non_conflicting_member() {
    let mut provider = provider();
    provider.extra_body.insert(
        "chat_template_kwargs".to_owned(),
        serde_json::json!({"enable_thinking": true}),
    );
    let request = build_request(
        &resolved_provider(&provider),
        &provider.models[0],
        &prompt(),
    );
    assert_eq!(
        request.extra_body["chat_template_kwargs"],
        serde_json::json!({"enable_thinking": true})
    );
}

#[test]
fn length_finish_reason_maps_to_length_stop_reason() {
    // Regression coverage for diagnosing local-server premature stops: a raw
    // Chat Completions `finish_reason: length` is distinct from a normal
    // end-turn and should survive into Tau's provider response metadata.
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {},
                "finish_reason": "length"
            }]
        }),
        &mut |_| {},
    )
    .expect("stream event should apply");

    assert_eq!(state.stop_reason(), ProviderStopReason::Length);
}

/// Full reasoning from a length-stopped response must replay as the immediately
/// preceding assistant item before Tau's exact reserved user instruction.
#[test]
fn full_reasoning_length_replays_exactly_before_continuation_instruction() {
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": { "reasoning_content": "retained exact reasoning" },
                "finish_reason": "length"
            }]
        }),
        &mut |_| {},
    )
    .expect("length stream event");
    assert_eq!(state.stop_reason(), ProviderStopReason::Length);
    let items = state.output_items();
    assert!(matches!(
        items.as_slice(),
        [ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
            kind: tau_proto::ReasoningTextKind::Full,
            text,
        })] if text == "retained exact reasoning"
    ));

    for replay_mode in [
        ReasoningReplay::ReasoningContent,
        ReasoningReplay::Reasoning,
        ReasoningReplay::Both,
    ] {
        let mut replay = prompt();
        replay.context = tau_proto::PromptContext {
            blocks: vec![
                tau_proto::ContextBlock::AssistantResponse(tau_proto::AssistantResponseBlock {
                    provider_response_id: None,
                    backend: None,
                    output_items: items.clone(),
                    usage: None,
                }),
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![ContextItem::Message(tau_proto::MessageItem {
                        provider_content: Vec::new(),
                        role: ContextRole::User,
                        content: vec![ContentPart::Text {
                            text: tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION.to_owned(),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    })],
                }),
            ],
        };
        let mut provider = provider();
        provider.compat.reasoning_replay = replay_mode;
        let request = build_request(&resolved_provider(&provider), &provider.models[0], &replay);
        let json = serde_json::to_value(request).expect("request json");
        let messages = json["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "assistant");
        assert!(messages[0]["content"].is_null());
        assert!(messages[0]["tool_calls"].is_null());
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(
            messages[1]["content"],
            tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION
        );
        assert_eq!(
            messages[0]["reasoning_content"].as_str(),
            matches!(
                replay_mode,
                ReasoningReplay::ReasoningContent | ReasoningReplay::Both
            )
            .then_some("retained exact reasoning")
        );
        assert_eq!(
            messages[0]["reasoning"].as_str(),
            matches!(
                replay_mode,
                ReasoningReplay::Reasoning | ReasoningReplay::Both
            )
            .then_some("retained exact reasoning")
        );
    }
}

/// Summary-only reasoning from a length-stopped response must never become
/// replay authority: the rebuilt request carries no assistant reasoning or
/// content before Tau's exact reserved user instruction.
#[test]
fn summary_only_length_reasoning_has_no_replay_authority() {
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": { "reasoning_content": "summary reasoning" },
                "finish_reason": "length"
            }]
        }),
        &mut |_| {},
    )
    .expect("length stream event");
    assert_eq!(state.stop_reason(), ProviderStopReason::Length);
    let items = state.output_items();
    // The adapter exposes streamed reasoning as Full by default in this
    // fixture; replace it with the summary form the harness marks ineligible.
    let items = items
        .iter()
        .map(|item| match item {
            ContextItem::ReasoningText(reasoning) => {
                ContextItem::ReasoningText(tau_proto::ReasoningTextItem {
                    kind: tau_proto::ReasoningTextKind::Summary,
                    ..reasoning.clone()
                })
            }
            other => other.clone(),
        })
        .collect::<Vec<_>>();
    for replay_mode in [
        ReasoningReplay::ReasoningContent,
        ReasoningReplay::Reasoning,
        ReasoningReplay::Both,
    ] {
        let mut replay = prompt();
        replay.context = tau_proto::PromptContext {
            blocks: vec![
                tau_proto::ContextBlock::AssistantResponse(tau_proto::AssistantResponseBlock {
                    provider_response_id: None,
                    backend: None,
                    output_items: items.clone(),
                    usage: None,
                }),
                tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![ContextItem::Message(tau_proto::MessageItem {
                        provider_content: Vec::new(),
                        role: ContextRole::User,
                        content: vec![ContentPart::Text {
                            text: tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION.to_owned(),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    })],
                }),
            ],
        };
        let mut provider = provider();
        provider.compat.reasoning_replay = replay_mode;
        let request = build_request(&resolved_provider(&provider), &provider.models[0], &replay);
        let json = serde_json::to_value(request).expect("request json");
        let messages = json["messages"].as_array().expect("messages array");
        assert_eq!(
            messages.len(),
            1,
            "summary-only reasoning emits no assistant replay message in mode {replay_mode:?}"
        );
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(
            messages[0]["content"],
            tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION
        );
    }
}

/// A non-null provider terminal outside Tau's supported stop contract must fail
/// explicitly rather than inheriting the stream state's default successful
/// end-turn classification.
#[test]
fn unknown_non_null_finish_reason_is_not_a_success() {
    for finish_reason in [serde_json::json!("content_filter"), serde_json::json!(17)] {
        let mut state = StreamState::new();
        let result = apply_event(
            &mut state,
            &serde_json::json!({
                "choices": [{
                    "delta": {"content": "tentative"},
                    "finish_reason": finish_reason
                }]
            }),
            &mut |_| {},
        );
        assert!(matches!(result, Err(LlmError::UnknownFinishReason)));
    }
}

#[test]
fn empty_end_turn_is_rejected_before_harness_completion() {
    // Regression: some local Chat Completions servers occasionally answer a
    // tool-result follow-up with `finish_reason: stop`, usage, and no content
    // or tool calls. Treating that as a normal turn silently marks the agent as
    // done with an empty message, so the backend must surface it as retryable.
    let state = StreamState::new();

    assert!(matches!(
        ensure_non_empty_end_turn(state),
        Err(LlmError::EmptyResponse)
    ));
}

#[test]
fn non_empty_end_turn_is_accepted() {
    // A normal assistant text response should not be affected by the empty-turn
    // guard.
    let mut state = StreamState::new();
    state
        .append_assistant_text_delta("done")
        .expect("stream event should apply");

    assert!(ensure_non_empty_end_turn(state).is_ok());
}

/// Ensures the HTTP status table terminalizes every unauthorized 4xx while
/// retaining each explicitly authorized retry status.
#[test]
fn http_status_classification_is_closed() {
    for (status, expected) in numeric_status_cases() {
        let error = LlmError::HttpStatus(status, r#"{"error":{"code":"unknown"}}"#.to_owned());
        match expected {
            NumericStatusExpectation::Terminal => {
                assert_eq!(
                    error.retry_decision(),
                    None,
                    "HTTP {status} must terminalize"
                );
                assert_eq!(
                    error.failure_kind(),
                    Some(tau_proto::ProviderFailureKind::RequestRejected),
                    "HTTP {status} must reject the unchanged request"
                );
            }
            NumericStatusExpectation::Retry(class) => {
                assert_eq!(
                    error
                        .retry_decision()
                        .expect("authorized status must retry")
                        .class,
                    class,
                    "HTTP {status} retry class"
                );
                assert_eq!(
                    error.failure_kind(),
                    None,
                    "HTTP {status} must not terminalize"
                );
            }
        }
    }
}

#[test]
fn tool_call_turn_is_accepted_without_text() {
    // Tool-call turns often have no assistant text; they are valid as long as a
    // parsed tool call is present.
    let mut state = StreamState::new();
    state.observed_finish_reason = Some(ProviderStopReason::ToolCalls);
    let call = state.tool_call_at_mut(0);
    call.id = "call-1".to_owned();
    call.name = "shell".to_owned();
    call.arguments = "{}".to_owned();

    assert!(ensure_non_empty_end_turn(state).is_ok());
}

#[test]
fn repeated_assistant_content_delta_aborts_stream_event() {
    // Ensures Chat Completions catches tight assistant text loops while parsing
    // stream deltas, before they become final assistant output.
    let mut state = StreamState::new();
    let result = apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": { "content": ".".repeat(1024) },
                "finish_reason": null
            }]
        }),
        &mut |_| {},
    );
    assert!(matches!(result, Err(LlmError::RepetitionDetected(_))));
    assert!(state.output_items().is_empty());
}

#[test]
fn repeated_tool_argument_delta_aborts_stream_event() {
    // Ensures Chat Completions catches tight exact function-argument loops from
    // providers before accepting the generated argument suffix.
    let mut state = StreamState::new();
    let result = apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "type": "function",
                        "function": { "name": "shell", "arguments": "_clone".repeat(12_000) }
                    }]
                },
                "finish_reason": null
            }]
        }),
        &mut |_| {},
    );
    assert!(matches!(result, Err(LlmError::RepetitionDetected(_))));
    let OutputItemAccumulator::ToolCall(call) = &state.output_items[0] else {
        panic!("tool call accumulator should exist");
    };
    assert!(call.arguments.is_empty());
}

#[test]
fn accepted_content_preserves_progress_when_later_tool_delta_repeats() {
    let mut state = StreamState::new();
    let mut observed_progress = SemanticProgress::None;
    let result = apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": {
                    "content": "ok",
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "name": "shell",
                            "arguments": "_clone".repeat(12_000)
                        }
                    }]
                }
            }]
        }),
        &mut |state| observed_progress = state.semantic_progress,
    );

    assert!(matches!(result, Err(LlmError::RepetitionDetected(_))));
    assert_eq!(observed_progress, SemanticProgress::Parsed);
}

#[test]
fn repeated_reasoning_delta_aborts_stream_event() {
    // Ensures Chat Completions catches tight reasoning loops independently from
    // assistant text and before accepting the reasoning suffix.
    let mut state = StreamState::new();
    let result = apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{
                "delta": { "reasoning_content": ".".repeat(1024) },
                "finish_reason": null
            }]
        }),
        &mut |_| {},
    );
    assert!(matches!(result, Err(LlmError::RepetitionDetected(_))));
    assert!(state.output_items().is_empty());
}
/// Canonical context identifiers terminalize even when the HTTP status would
/// otherwise request a throttled retry.
#[test]
fn canonical_context_error_bypasses_retry_scheduler() {
    for body in [
        r#"{"error":{"code":"context_length_exceeded","type":"rate_limit_exceeded"}}"#,
        r#"{"error":{"code":"rate_limit_exceeded","type":"context_length_exceeded"}}"#,
        r#"{"error":{"code":"rate_limit_exceeded","type":"exceed_context_size_error"}}"#,
    ] {
        let error = LlmError::HttpStatus(429, body.to_owned());
        assert_eq!(error.retry_decision(), None);
        assert_eq!(
            error.failure_kind(),
            Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
        );
    }
}

/// llama.cpp's current HTTP 400 envelope is precise context-capacity feedback,
/// while an adjacent generic invalid request remains a deterministic rejection.
#[test]
fn llama_cpp_http_context_error_is_typed_without_broadening_other_400s() {
    let context = LlmError::HttpStatus(
        400,
        r#"{"error":{"code":400,"message":"request exceeds context","type":"exceed_context_size_error","n_prompt_tokens":4390,"n_ctx":4096}}"#
            .to_owned(),
    );
    assert_eq!(context.retry_decision(), None);
    assert_eq!(
        context.failure_kind(),
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );

    let invalid = LlmError::HttpStatus(
        400,
        r#"{"error":{"code":400,"type":"invalid_request_error"}}"#.to_owned(),
    );
    assert_eq!(invalid.retry_decision(), None);
    assert_eq!(
        invalid.failure_kind(),
        Some(tau_proto::ProviderFailureKind::RequestRejected)
    );
}

/// Ensures bounded raw HTTP bodies remain private classification/debug input
/// and never cross the typed attempt facade into a public final error.
#[test]
fn terminal_http_failure_redacts_provider_body() {
    let secret = "SENTINEL_PROVIDER_BODY_SECRET";
    let error = LlmError::HttpStatus(400, format!(r#"{{"error":{{"message":"{secret}"}}}}"#));
    let AttemptOutcome::Terminal(failure) = finish_attempt(Err(error), SemanticProgress::None)
    else {
        panic!("deterministic HTTP 400 must be terminal");
    };
    assert_eq!(
        failure.failure_kind,
        Some(tau_proto::ProviderFailureKind::RequestRejected)
    );
    assert!(!failure.message.contains(secret));
    assert_eq!(failure.message, "LLM error: provider returned HTTP 400");
}

/// Ensures each exact approved identifier overrides deterministic status
/// through every reviewed HTTP and streamed authority path.
#[test]
fn approved_structured_identifiers_override_deterministic_status() {
    for (identifier, expected) in [
        ("usage_limit_reached", RetryClass::UsageWindow),
        ("rate_limit_exceeded", RetryClass::Throttle),
        ("quota_exceeded", RetryClass::Account),
        ("billing_hard_limit_reached", RetryClass::Account),
        ("insufficient_quota", RetryClass::Account),
        ("usage_not_included", RetryClass::Account),
        ("credits_exhausted", RetryClass::Account),
        ("invalid_api_key", RetryClass::Auth),
        ("authentication_error", RetryClass::Auth),
        ("invalid_authentication", RetryClass::Auth),
        ("token_expired", RetryClass::Auth),
        ("unauthorized", RetryClass::Auth),
        ("overloaded_error", RetryClass::Overload),
        ("server_error", RetryClass::Overload),
        ("upstream_timeout", RetryClass::Overload),
    ] {
        for field in ["code", "type"] {
            let body = format!(r#"{{"error":{{"{field}":"{identifier}"}}}}"#);
            let http = LlmError::HttpStatus(405, body);
            assert_eq!(
                http.retry_decision()
                    .expect("approved canonical identifier must retry")
                    .class,
                expected,
                "HTTP {field} identifier {identifier}"
            );
            assert_eq!(
                http.failure_kind(),
                None,
                "HTTP {field} identifier {identifier}"
            );
        }

        for (path, error) in [
            ("code", serde_json::json!({"code": identifier})),
            ("type", serde_json::json!({"code": 415, "type": identifier})),
            (
                "metadata.error_type",
                serde_json::json!({
                    "code": 415,
                    "metadata": {"error_type": identifier}
                }),
            ),
        ] {
            let streamed = classify_stream_error(error.as_object().expect("streamed error object"));
            assert_eq!(
                streamed
                    .retry
                    .expect("approved streamed identifier must retry")
                    .class,
                expected,
                "streamed {path} identifier {identifier}"
            );
            assert_eq!(
                streamed.failure_kind, None,
                "streamed {path} identifier {identifier}"
            );
        }
    }
}

/// Ensures unreviewed recursive HTTP metadata and provider prose cannot turn a
/// deterministic rejection into a retry.
#[test]
fn deterministic_http_status_ignores_unreviewed_structured_paths_and_prose() {
    for body in [
        r#"{"error":{"metadata":{"error_type":"rate_limit_exceeded"}}}"#,
        r#"{"error":{"message":"temporary upstream failure"},"echo":{"code":"rate_limit_exceeded"}}"#,
        r#"{"error":{"message":"temporary (type=content_policy_violation)"}}"#,
    ] {
        assert_eq!(retry_decision_for_http_error(405, body, None), None);
        assert_eq!(
            http_failure_kind(405, body),
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        );
    }
}

/// Ensures a reviewed streamed context identifier beats numeric throttling and
/// never becomes assistant transcript text.
#[test]
fn streamed_context_error_is_typed_terminal_without_assistant_output() {
    let mut state = StreamState::new();
    let error = apply_event(
        &mut state,
        &serde_json::json!({
            "error": {
                "code": 429,
                "metadata": {"error_type": "context_length_exceeded"},
                "message": "untrusted provider prose"
            }
        }),
        &mut |_| {},
    )
    .expect_err("stream error must stop parsing");

    assert!(state.output_items().is_empty());
    assert_eq!(error.to_string(), "provider returned a streamed error");
    let AttemptOutcome::Terminal(failure) = finish_attempt(Err(error), SemanticProgress::None)
    else {
        panic!("context stream error must be terminal");
    };
    assert_eq!(
        failure.failure_kind,
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );
}

/// llama.cpp's SSE-wrapped current typed error must terminalize as context
/// exhaustion rather than becoming an empty or retryable response.
#[test]
fn llama_cpp_streamed_context_error_is_typed_terminal() {
    let bytes = concat!(
        "data: {\"error\":{\"code\":400,\"message\":\"request exceeds context\",",
        "\"type\":\"exceed_context_size_error\"}}\n\n",
        "data: [DONE]\n\n",
    );
    let mut state = StreamState::new();
    let mut raw_events = DebugEventCapture::new(false);
    let error = read_chat_stream_body(
        path_std_io::Cursor::new(bytes),
        &mut state,
        &mut raw_events,
        &prompt().agent_prompt_id,
        &mut |_| {},
        &mut || false,
    )
    .expect_err("typed llama.cpp SSE error must stop parsing");
    let AttemptOutcome::Terminal(failure) = finish_attempt(Err(error), state.semantic_progress)
    else {
        panic!("typed llama.cpp SSE error must terminalize");
    };
    assert_eq!(failure.progress, SemanticProgress::None);
    assert_eq!(
        failure.failure_kind,
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );
}

/// Provider errors are applied before same-event content, so an error-bearing
/// event cannot fabricate semantic progress and suppress an otherwise safe
/// retry.
#[test]
fn same_event_error_precedes_content_progress() {
    let mut state = StreamState::new();
    let error = apply_event(
        &mut state,
        &serde_json::json!({
            "error": {"code": "server_error"},
            "choices": [{"delta": {"content": "must not be accepted"}}],
        }),
        &mut |_| {},
    )
    .expect_err("stream error must own the event");
    let AttemptOutcome::Retryable { progress, .. } =
        finish_attempt(Err(error), state.semantic_progress)
    else {
        panic!("pre-progress overload remains retryable");
    };
    assert_eq!(progress, SemanticProgress::None);
    assert!(state.output_items().is_empty());
}

/// Empty or fragmented thinking syntax is parser framing, not accepted model
/// work; only an actual assistant/reasoning byte may prohibit a finite retry.
#[test]
fn thinking_delimiters_do_not_count_as_retry_progress() {
    for (content, expected_progress) in [
        ("<thi", SemanticProgress::None),
        ("<think></think>", SemanticProgress::None),
        ("<think>x", SemanticProgress::Parsed),
        ("x", SemanticProgress::Parsed),
    ] {
        let events = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n\
             data: {{malformed-json}}",
            serde_json::to_string(content).expect("content JSON")
        );
        let server = ScriptedTcpServer::spawn(move |mut socket| {
            let mut request = [0_u8; 16 * 1024];
            let _ = path_std_io::Read::read(&mut socket, &mut request).expect("read request");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{events}",
                events.len()
            );
            socket
                .write_all(response.as_bytes())
                .expect("write streamed response");
        });
        let mut configured = provider();
        configured.base_url = format!("http://{}/v1", server.address());
        let model = configured.models[0].clone();
        let resolved = resolved_provider(&configured);
        let outcome = run_attempt(
            &prompt(),
            &resolved,
            &model,
            false,
            &mut |_| {},
            &mut || false,
            &tau_provider::OutboundNetworkPolicy::from_environment(
                path_std_collections::BTreeMap::new(),
                None,
            ),
        );
        server.finish();

        let AttemptOutcome::Retryable { progress, .. } = outcome else {
            panic!("malformed stream remains a finite retry candidate");
        };
        assert_eq!(progress, expected_progress, "content {content:?}");
    }
}

/// Ensures every reviewed streamed context path takes precedence over a known
/// retry identifier and numeric throttling where that status is representable.
#[test]
fn streamed_context_identifier_paths_bypass_retry_scheduler() {
    for (path, error) in [
        (
            "code",
            serde_json::json!({
                "code": "context_length_exceeded",
                "type": "rate_limit_exceeded"
            }),
        ),
        (
            "type",
            serde_json::json!({
                "code": 429,
                "type": "context_length_exceeded",
                "metadata": {"error_type": "rate_limit_exceeded"}
            }),
        ),
        (
            "metadata.error_type",
            serde_json::json!({
                "code": 429,
                "type": "rate_limit_exceeded",
                "metadata": {"error_type": "context_length_exceeded"}
            }),
        ),
    ] {
        let failure = classify_stream_error(error.as_object().expect("streamed error object"));
        assert_eq!(
            failure.retry, None,
            "streamed {path} context must terminalize"
        );
        assert_eq!(
            failure.failure_kind,
            Some(tau_proto::ProviderFailureKind::ContextWindowExceeded),
            "streamed {path} context must override retry signals"
        );
    }
}

/// Ensures only the reviewed streamed metadata path and exact identifiers can
/// classify context recovery; arbitrary metadata and provider prose stay
/// unknown.
#[test]
fn streamed_error_ignores_unknown_nested_metadata_and_prose() {
    for error in [
        serde_json::json!({
            "metadata": {
                "error_type": "unknown_provider_error",
                "nested": {"error_type": "context_length_exceeded"}
            },
            "message": "context_length_exceeded"
        }),
        serde_json::json!({
            "metadata": {"context_length_exceeded": true},
            "message": "context_length_exceeded"
        }),
    ] {
        let failure = classify_stream_error(error.as_object().expect("error object"));
        assert_eq!(failure.failure_kind, None);
        assert_eq!(
            failure
                .retry
                .expect("unknown streamed error is retryable")
                .class,
            RetryClass::Unknown
        );
    }
}

/// Ensures the reviewed streamed metadata path maps an allowlisted retry
/// identifier, while provider-authored prose remains outside the outcome.
#[test]
fn streamed_allowlisted_metadata_retry_error_is_typed_retryable() {
    let mut state = StreamState::new();
    let error = apply_event(
        &mut state,
        &serde_json::json!({
            "error": {
                "code": 400,
                "metadata": {"error_type": "rate_limit_exceeded"},
                "message": "secret-bearing arbitrary text"
            }
        }),
        &mut |_| {},
    )
    .expect_err("stream error must stop parsing");

    assert!(state.output_items().is_empty());
    assert!(!error.to_string().contains("secret-bearing"));
    let AttemptOutcome::Retryable {
        decision, progress, ..
    } = finish_attempt(Err(error), SemanticProgress::Parsed)
    else {
        panic!("allowlisted streamed metadata must be retryable");
    };
    assert_eq!(decision.class, RetryClass::Throttle);
    assert_eq!(progress, SemanticProgress::Parsed);
}

#[test]
fn malformed_non_null_stream_error_fails_closed_before_choices() {
    for malformed in [
        serde_json::json!("fatal"),
        serde_json::json!(500),
        serde_json::json!(["fatal"]),
    ] {
        let mut state = StreamState::new();
        let result = apply_event(
            &mut state,
            &serde_json::json!({
                "error": malformed,
                "choices": [{"delta": {"content": "must-not-commit"}}]
            }),
            &mut |_| {},
        );
        assert!(matches!(result, Err(LlmError::StreamError(_))));
        assert!(state.output_items().is_empty());
    }
}

/// Ensures streamed numeric statuses use the same closed table as HTTP
/// responses, including 405 and 415 deterministic request rejections.
#[test]
fn streamed_numeric_status_classification_is_closed() {
    for (status, expected) in numeric_status_cases() {
        let failure = classify_stream_error(
            serde_json::json!({"code": status, "message": "ignored"})
                .as_object()
                .expect("streamed error object"),
        );
        match expected {
            NumericStatusExpectation::Terminal => {
                assert_eq!(failure.retry, None, "streamed {status} must terminalize");
                assert_eq!(
                    failure.failure_kind,
                    Some(tau_proto::ProviderFailureKind::RequestRejected),
                    "streamed {status} must reject the unchanged request"
                );
            }
            NumericStatusExpectation::Retry(class) => {
                assert_eq!(
                    failure
                        .retry
                        .expect("authorized streamed status must retry")
                        .class,
                    class,
                    "streamed {status} retry class"
                );
                assert_eq!(
                    failure.failure_kind, None,
                    "streamed {status} must not terminalize"
                );
            }
        }
    }
}

/// Ensures nullable optional error members on ordinary stream chunks are not
/// mistaken for provider failures.
#[test]
fn null_stream_error_is_ignored() {
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "error": null,
            "choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]
        }),
        &mut |_| {},
    )
    .expect("nullable error is not a failure");
    assert_eq!(state.output_items(), vec![assistant_text_item("ok")]);
}

/// Ensures incomplete tool slots retain their backend index so later metadata
/// cannot shift and duplicate already-sampled assistant text.
#[test]
fn progress_materialization_preserves_incomplete_tool_slot_indices() {
    let mut state = StreamState::new();
    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"delta": {"tool_calls": [{
                "index": 0, "id": "call-1", "function": {"arguments": "{}"}
            }]}}]
        }),
        &mut |_| {},
    )
    .expect("partial tool");
    apply_event(
        &mut state,
        &serde_json::json!({"choices": [{"delta": {"content": "hello"}}]}),
        &mut |_| {},
    )
    .expect("interleaved text");
    let before = state.indexed_output_items();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].output_index, 1);

    apply_event(
        &mut state,
        &serde_json::json!({
            "choices": [{"delta": {"tool_calls": [{
                "index": 0, "function": {"name": "lookup"}
            }]}}]
        }),
        &mut |_| {},
    )
    .expect("late tool name");
    let after = state.indexed_output_items();
    assert_eq!(
        after
            .iter()
            .map(|output| output.output_index)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
}

/// Ensures scalar and borrowed display sampling at chunk cadence never
/// materializes or reparses the growing tool output.
#[test]
fn semantic_progress_checks_do_not_materialize_growing_output() {
    OUTPUT_MATERIALIZATIONS.with(|count| count.set(0));
    let mut state = StreamState::new();
    for index in 0..1_000 {
        state
            .append_tool_arguments_delta(0, &format!("{index},"))
            .expect("tool argument delta");
        let progress = AttemptProgress { state: &state };
        assert_eq!(progress.semantic_progress(), SemanticProgress::Parsed);
        let _ = progress.response_bytes_received();
        progress.visit_display_output(|_| panic!("tool input is not display output"));
    }
    assert_eq!(OUTPUT_MATERIALIZATIONS.with(std::cell::Cell::get), 0);
    let _ = state.indexed_output_items();
    assert_eq!(OUTPUT_MATERIALIZATIONS.with(std::cell::Cell::get), 1);
}

/// Borrowed due-sample projections preserve reasoning/message interleave and
/// multibyte text without creating a typed snapshot.
#[test]
fn borrowed_display_projection_preserves_interleave_and_unicode() {
    OUTPUT_MATERIALIZATIONS.with(|count| count.set(0));
    let mut state = StreamState::new();
    state
        .append_reasoning_delta("why 雪")
        .expect("reasoning delta");
    state
        .append_assistant_text_delta("answer λ")
        .expect("assistant delta");
    let mut display = Vec::new();
    AttemptProgress { state: &state }.visit_display_output(|output| {
        display.push((output.output_index, output.kind, output.text.to_owned()));
    });
    assert_eq!(
        display,
        vec![
            (0, DisplayOutputKind::Reasoning, "why 雪".to_owned()),
            (1, DisplayOutputKind::Message, "answer λ".to_owned()),
        ]
    );
    assert_eq!(OUTPUT_MATERIALIZATIONS.with(std::cell::Cell::get), 0);
}

/// Terminal projection must move assistant and raw tool-argument buffers into
/// durable items instead of cloning the parser-owned allocations.
#[test]
fn terminal_projection_moves_owned_payload_buffers() {
    let mut state = StreamState::new();
    state.output_items.push(OutputItemAccumulator::Message(
        "message payload".repeat(256),
    ));
    let call = state.tool_call_at_mut(0);
    call.id = "call-1".to_owned();
    call.name = "lookup".to_owned();
    call.arguments = format!(r#"{{"value":"{}"}}"#, "a".repeat(4_096));
    let message_pointer = match &state.output_items[0] {
        OutputItemAccumulator::Message(text) => text.as_ptr(),
        _ => panic!("first slot must be assistant text"),
    };
    let arguments_pointer = match &state.output_items[1] {
        OutputItemAccumulator::ToolCall(call) => call.arguments.as_ptr(),
        _ => panic!("second slot must be a tool call"),
    };

    let (items, indices) = state.into_output_items();
    assert_eq!(indices, vec![0, 1]);
    let ContextItem::Message(message) = &items[0] else {
        panic!("first durable item must be assistant text");
    };
    let ContentPart::Text { text } = &message.content[0] else {
        panic!("assistant content must be text");
    };
    let ContextItem::ToolCall(call) = &items[1] else {
        panic!("second durable item must be a tool call");
    };
    assert_eq!(text.as_ptr(), message_pointer);
    assert_eq!(
        call.raw_arguments_json
            .as_deref()
            .expect("raw function arguments")
            .as_ptr(),
        arguments_pointer
    );
}

/// Buffered think-tag prefixes and tool-call identifiers are framing metadata;
/// only a non-empty tool name or arguments becomes accepted semantic work.
#[test]
fn partial_buffer_and_tool_identifiers_are_not_semantic_progress() {
    let mut content = StreamState::new();
    append_content_delta(&mut content, "<thi").expect("partial think tag");
    assert_eq!(content.semantic_progress, SemanticProgress::None);
    assert!(content.output_items().is_empty());

    let mut tool = StreamState::new();
    apply_event(
        &mut tool,
        &serde_json::json!({
            "choices": [{"delta": {"tool_calls": [{
                "index": 0, "id": "call-only", "function": {}
            }]}}]
        }),
        &mut |_| {},
    )
    .expect("partial tool metadata");
    assert_eq!(tool.semantic_progress, SemanticProgress::None);
    assert!(tool.output_items().is_empty());

    apply_event(
        &mut tool,
        &serde_json::json!({
            "choices": [{"delta": {"tool_calls": [{
                "index": 0, "function": {"name": "lookup"}
            }]}}]
        }),
        &mut |_| {},
    )
    .expect("accepted tool name");
    assert_eq!(tool.semantic_progress, SemanticProgress::Parsed);
}

/// Chat Completions must lower a typed synthetic compaction summary as the
/// exact accepted bytes under the existing provider-facing user role.
#[test]
fn synthetic_compaction_summary_lowers_as_exact_user_message() {
    let block = tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
        items: vec![ContextItem::Message(tau_proto::MessageItem {
            provider_content: Vec::new(),
            role: ContextRole::User,
            content: vec![ContentPart::SyntheticCompactionSummary {
                text: "exact <summary> bytes".to_owned(),
            }],
            phase: None,
            responses_raw_json: None,
        })],
    });
    let mut messages = Vec::new();
    append_context_block(
        &block,
        ReasoningReplay::default(),
        &mut ImageRequestBudget::new(false, None),
        &mut messages,
    );

    assert_eq!(
        messages,
        [serde_json::json!({
            "role": "user",
            "content": "exact <summary> bytes",
        })]
    );
}

/// Opt-in applies only to supported ordinary UI answers. Never replace the
/// model's tool-selection grammar or infer that unresolved tools are absent.
#[test]
fn json_schema_response_format_requires_a_compatible_tool_free_prompt() {
    use serde_json::json;
    let provider = provider();
    let mut config = resolved_provider(&provider);
    let model = &provider.models[0];
    let schema = json!({"type":"object","properties":{"a":{"type":"array","items":{"enum":["a","b"]}}},"required":["a"],"additionalProperties":false});
    let mut created = prompt();
    created.ctx_id = Some("script".into());
    created.response_schema = Some(Box::new(schema.clone()));
    let body = |config: &AttemptConfig, prompt: &tau_proto::AgentPromptCreated| {
        serde_json::to_value(build_request(config, model, prompt)).expect("serialize request")
    };
    assert!(body(&config, &created).get("response_format").is_none());
    config.compat.json_schema = true;
    assert_eq!(
        body(&config, &created)["response_format"],
        json!({
            "type":"json_schema", "json_schema":{"name":"tau_final","schema":schema}
        })
    );
    let mut with_tools = created.clone();
    with_tools.tools = cache_prefix_prompt().tools;
    let tool_request = body(&config, &with_tools);
    assert!(tool_request.get("response_format").is_none());
    assert_eq!(tool_request["tool_choice"], "auto");
    let mut with_ref = created.clone();
    with_ref.tools_ref = Some(tau_proto::PromptToolsRef {
        base_agent_prompt_id: created.agent_prompt_id.clone(),
    });
    let mut hosted = created.clone();
    hosted
        .hosted_tools
        .push(tau_proto::HostedToolDefinition::WebSearch {
            access: tau_proto::ProviderWebSearchAccess::Cached,
            context_size: None,
            allowed_domains: vec![],
        });
    let mut side = created.clone();
    side.tool_choice = ToolChoice::None;
    let mut continuation = created.clone();
    continuation.ctx_id = None;
    for request in [side, hosted, with_ref, continuation] {
        assert!(body(&config, &request).get("response_format").is_none());
    }
    for unsupported in [
        json!(true),
        json!({"type":"string","pattern":"x"}),
        json!({"type":"integer","oneOf":[{"const":1}]}),
        json!({"type":"object","properties":{"field":{"type":"object","$ref":"#"}}}),
        json!({"enum":(0..17).map(|n|format!("item-{n}")).collect::<Vec<_>>()}),
        json!({"enum":[1,2],"type":"integer"}),
        json!({"const":1,"minimum":2}),
    ] {
        created.response_schema = Some(Box::new(unsupported));
        assert!(body(&config, &created).get("response_format").is_none());
    }
}

#[test]
fn scheme_exec_grammar_targets_only_the_visible_enabled_function() {
    let model = provider().models[0].clone();
    let mut config = resolved_provider(&provider());
    let mut created = prompt();
    let parameters = serde_json::json!({
        "type":"object","properties":{"code":{"type":"string"},"vm_id":{"type":"string"}},
        "required":["code"]
    });
    created.tools.push(ToolDefinition {
        name: tau_proto::ToolName::new("exec"),
        model_visible_name: Some(tau_proto::ToolName::new("run_code")),
        description: Some("Run restricted Scheme".into()),
        parameters: Some(parameters.clone()),
        format: None,
        tool_type: ToolType::Function,
    });
    let wire = |config: &AttemptConfig, prompt: &tau_proto::AgentPromptCreated| {
        serde_json::to_value(build_request(config, &model, prompt)).expect("wire")
    };
    let baseline = wire(&config, &created);
    assert!(baseline.get("tool_argument_grammars").is_none());
    config.compat.scheme_exec_grammar = true;
    assert_eq!(wire(&config, &created), baseline);
    created.tools[0].parameters.as_mut().expect("schema")["properties"]["code"]
        [tau_proto::SCHEME_EXEC_MARKER] = true.into();
    config.compat.scheme_exec_grammar = false;
    assert_eq!(wire(&config, &created), baseline);
    config.compat.scheme_exec_grammar = true;
    let mut expected = baseline;
    expected["tool_argument_grammars"] = serde_json::json!([{
        "name": "run_code","parameter":"code","syntax":"lark",
        "definition":include_str!("scheme.lark")
    }]);
    assert_eq!(wire(&config, &created), expected);

    // Set the limit one byte below what the constrained
    // request needs. Summary must reuse the same omission.
    let mut summary = created.clone();
    summary
        .context
        .blocks
        .push(image_tool_results_block("image", [1; 2048]));
    let full = build_request(&config, &limited_vision_model(32 * 1024 * 1024), &summary);
    let limit = serde_json::to_vec(&full).expect("JSON").len() as u32 - 1;
    let limited = limited_vision_model(limit);
    let ordinary = build_request(&config, &limited, &summary);
    assert_eq!(ordinary.messages[1]["content"][1]["type"], "text");
    assert!(ordinary.tool_argument_grammars.is_some());
    config.compat.scheme_exec_grammar = false;
    let fits = build_request(&config, &limited, &summary);
    assert_eq!(fits.messages[1]["content"][1]["type"], "image_url");
    config.compat.scheme_exec_grammar = true;
    summary.operation = tau_proto::PromptOperation::StandaloneCompaction;
    summary
        .context
        .blocks
        .push(tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![ContextItem::CompactionTrigger],
            },
        ));
    config.local_summary_compaction = LocalSummaryCompactionConfig::default_for(8_192);
    let compact = build_request(&config, &limited, &summary);
    assert_eq!(compact.tools, ordinary.tools);
    assert_eq!(
        &compact.messages[..ordinary.messages.len()],
        ordinary.messages
    );
    assert!(compact.tool_argument_grammars.is_none());

    created.tool_choice = ToolChoice::None;
    for selector in [false, true] {
        config.compat.tool_choice = selector;
        let disabled = wire(&config, &created);
        assert!(disabled.get("tool_argument_grammars").is_none());
        if selector {
            assert_eq!(disabled["tools"][0]["function"]["parameters"], parameters);
        }
    }
    created.tools.clear();
    created.tool_choice = ToolChoice::Auto;
    assert!(
        wire(&config, &created)
            .get("tool_argument_grammars")
            .is_none()
    );
}

#[test]
fn final_literal_progress_observes_cancellation_and_deadlines() {
    for tail in ["\n\ndata: [DONE]\n\n", ""] {
        let events = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"<\"}},\"finish_reason\":\"stop\"}}]}}{tail}"
        );
        assert_callback_crossing_idle_yields_deadline(&events);

        let server = spawn_sse_server(events);
        let mut configured = provider();
        configured.base_url = format!("http://{}/v1", server.address());
        let canceled = std::cell::Cell::new(false);
        let outcome = run_attempt(
            &prompt(),
            &resolved_provider(&configured),
            &configured.models[0],
            false,
            &mut |update| {
                if matches!(update, AttemptUpdate::Progress(progress) if progress.has_timed_semantic_output())
                {
                    canceled.set(true);
                }
            },
            &mut || canceled.get(),
            &tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
        );
        server.finish();
        assert!(matches!(
            outcome,
            AttemptOutcome::Canceled {
                progress: SemanticProgress::Parsed,
                ..
            }
        ));
    }
}

#[test]
fn split_crlf_at_sse_limit_allows_only_one_framing_byte() {
    for &next in b"\n\rx" {
        let mut pending = vec![b'x'; MAX_SSE_LINE_BYTES];
        pending.push(b'\r');
        assert!(
            take_complete_sse_lines(&mut pending)
                .expect("pending CR may frame the line")
                .is_empty()
        );
        pending.push(next);
        let result = take_complete_sse_lines(&mut pending);
        if next == b'\n' {
            assert_eq!(result.expect("split CRLF").len(), MAX_SSE_LINE_BYTES + 2);
            assert!(pending.is_empty());
        } else {
            assert!(result.is_err());
        }
    }
}
