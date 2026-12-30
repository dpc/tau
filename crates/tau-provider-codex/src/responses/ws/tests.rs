use std::cell::OnceCell;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::{collections as path_std_collections, net as path_std_net};

use rustls::{crypto as path_rustls_crypto, pki_types as path_rustls_pki_types};
use tungstenite::http as path_tungstenite_http;

use crate::attempt_failure as path_crate_attempt_failure;
use crate::cache_diagnostic::{CacheAttempt, tests as cache_capture_tests};
use crate::common::OutputItemAccumulator;

mod connection_diagnostics;
mod direct_target_canary;
mod media_omission;
mod owner_timing;
mod reasoning_item_run;
mod reported;
mod request_difference;
mod response_capture;
mod scripted_tcp_server;
mod test_ca;
mod test_server;

/// An uninterrupted stream of hosted lookups stops before the provider's
/// terminal event even without assistant text or a client tool call.
#[test]
fn hosted_web_loop_surfaces_terminal_error_without_repair() {
    let (mut conn, inbound, mut outbound) = test_ws_conn();
    let queue = |text: String| {
        inbound
            .send_blocking(InboundEvent::Event {
                text: text.into(),
                read: None,
            })
            .expect("queue scripted WebSocket event");
    };
    let query = r#"time: {"utc_offset":"-05:00"}"#;
    for id in 0..6 {
        let mut action = serde_json::json!({
            "type": "search",
            "sources": [{"type": "url", "url": format!("https://example.com/result/{id}")}]
        });
        if id % 2 == 0 {
            action["query"] = serde_json::json!(query);
        } else {
            action["queries"] = serde_json::json!([query]);
        }
        for (event, status) in [("added", "in_progress"), ("done", "completed")] {
            queue(
                serde_json::json!({
                    "type": format!("response.output_item.{event}"),
                    "output_index": id,
                    "item": {
                        "type": "web_search_call", "id": format!("ws_{id}"), "status": status,
                        "action": action
                    }
                })
                .to_string(),
            );
        }
    }
    queue(r#"{"type":"response.completed","response":{"id":"must-not-commit"}}"#.to_owned());
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let error = match conn.run_turn(
        &config,
        "ap-hosted-loop",
        &fixture.payload(),
        None,
        &mut NeverAbort,
        &mut |_| {},
        &mut |_| {},
    ) {
        Ok(_) => panic!("hosted loop must not accept the response terminal"),
        Err(error) => error,
    };
    assert!(matches!(error.root_error(), LlmError::HostedActionLoop));
    assert_eq!(conn.inbound_rx.len(), 1, "terminal remains unread");
    assert!(outbound.try_recv().is_ok(), "one response was dispatched");
    assert!(outbound.try_recv().is_err(), "no second response queued");
    assert_eq!(
        super::super::pool::recovery_decision(&error, false),
        super::super::pool::RecoveryDecision::Surface,
        "even a stream without visible progress must not replay on a new socket",
    );
    let error = crate::CodexError(error);
    assert!(error.retry_decision().is_none());
    assert!(error.failure_kind().is_none());
    assert!(error.repetition().is_none(), "no automatic text-loop pivot");
    assert_eq!(
        error.to_string(),
        "provider repeated the same hosted web action; response stopped"
    );
}

const FUTURE_MESSAGE: &str = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"future_part","payload":"private"}]}}"#;
const SUMMARY: &str = r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"summary"}]}}"#;

fn replay_messages(
    mode: crate::ResponseMode,
    events: &[&str],
) -> Result<super::StreamState, LlmError> {
    let mut stream = events.to_vec();
    stream.push(r#"{"type":"response.completed"}"#);
    super::parse_frames(&stream, mode, &mut |_| {})
}

#[test]
fn local_summary_skips_replay_only_messages_even_after_phase_added() {
    let added = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","phase":"commentary","content":[]}}"#;
    for events in [
        &[FUTURE_MESSAGE, SUMMARY][..],
        &[added, FUTURE_MESSAGE, SUMMARY],
    ] {
        let state =
            replay_messages(crate::ResponseMode::LocalSummary, events).expect("replay messages");
        assert!(matches!(state.output_items.as_slice(),
            [OutputItemAccumulator::Empty, OutputItemAccumulator::Message(message)] if message.text == "summary"));
        assert_eq!(
            crate::local_compaction::validate_narrative(state)
                .expect("single narrative")
                .narrative,
            "summary"
        );
    }
    let state = replay_messages(crate::ResponseMode::LocalSummary, &[FUTURE_MESSAGE])
        .expect("replay messages");
    assert!(state.output_items.is_empty());
    assert_eq!(
        crate::local_compaction::validate_narrative(state)
            .expect_err("no narrative")
            .failure_kind(),
        Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
    );

    let ordinary = replay_messages(crate::ResponseMode::Ordinary, &[FUTURE_MESSAGE, SUMMARY])
        .expect("replay messages");
    let OutputItemAccumulator::UnknownProviderItem(item) = &ordinary.output_items[0] else {
        panic!("ordinary inference must preserve the opaque message");
    };
    assert_eq!(
        item.raw_json(),
        r#"{"type":"message","role":"assistant","content":[{"type":"future_part","payload":"private"}]}"#
    );
}

/// An empty completed message can still carry a raw sidecar charged by live
/// admission. Replacing it must release that payload but keep the slot.
#[test]
fn local_summary_releases_discarded_empty_message_payload() {
    let mut state = StreamState::new();
    let raw = r#"{"type":"message","role":"assistant","content":[]}"#;
    let event = serde_json::json!({
        "type": "response.output_item.done", "output_index": 0,
        "item": serde_json::from_str::<serde_json::Value>(raw).expect("message")
    });
    apply_ws_json_event(&mut state, &event, Some(raw), &mut |_| {}).expect("empty message");
    let before = state.admitted_retained_state_bytes();
    let future = serde_json::from_str(FUTURE_MESSAGE).expect("future message");
    crate::local_compaction::validate_event(&future).expect("unknown part");
    assert!(crate::local_compaction::ignore_event(&future, &mut state));
    assert_eq!(
        state.admitted_retained_state_bytes(),
        before - raw.len() as u64
    );
    assert_eq!(
        state.admitted_retained_state_bytes(),
        state.logical_retained_bytes()
    );
}

#[test]
fn local_summary_preserves_known_text_and_rejects_two_messages() {
    let delta = r#"{"type":"response.output_text.delta","output_index":0,"delta":"known"}"#;
    let mixed = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"future_part"},{"type":"output_text","text":"known"}]}}"#;
    for events in [&[delta, FUTURE_MESSAGE][..], &[mixed]] {
        let state =
            replay_messages(crate::ResponseMode::LocalSummary, events).expect("replay messages");
        assert_eq!(
            crate::local_compaction::validate_narrative(state)
                .expect("single narrative")
                .narrative,
            "known"
        );
    }
    let state = replay_messages(crate::ResponseMode::LocalSummary, &[mixed, SUMMARY])
        .expect("replay messages");
    assert!(matches!(
        crate::local_compaction::validate_narrative(state),
        Err(LlmError::InvalidResponse(_))
    ));
}

#[test]
fn local_summary_unknown_parts_do_not_mask_invalid_events() {
    let refusal = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"future_part"},{"type":"refusal"}]}}"#;
    for invalid in [
        refusal.to_owned(),
        FUTURE_MESSAGE.replace(":0", ":-1"),
        FUTURE_MESSAGE.replace(":0", ":1024"),
    ] {
        assert!(
            matches!(replay_messages(crate::ResponseMode::LocalSummary, &[&invalid, SUMMARY]),
            Err(error) if matches!(error.root_error(), LlmError::InvalidResponse(_)))
        );
    }
}

const COMPACT_QUOTA_FRAME: &str = r#"{"type":"codex.rate_limits","plan_type":"plus","rate_limits":{"secondary":{"used_percent":45,"window_minutes":10080,"reset_at":1700600000}}}"#;

/// The replay parser must skip unknown events/items exactly like live native
/// compaction, including when the recognized compact item is not slot zero.
#[test]
fn native_compaction_replay_ignores_additive_items_and_metadata() {
    let stream = [
        r#"{"type":"future.telemetry","response":"private metadata"}"#,
        r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"future_item"}}"#,
        r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"compaction","id":"cmp_1"}}"#,
        r#"{"type":"response.compaction.compacting","output_index":1,"item_id":"cmp_1"}"#,
        COMPACT_QUOTA_FRAME,
        r#"{"type":"response.content_part.added","output_index":1,"part":{"type":"future_part","payload":"ignored"}}"#,
        r#"{"type":"response.content_part.done","output_index":1,"part":{"type":"future_part","payload":"ignored"}}"#,
        r#"{"type":"response.reasoning_summary_part.added","output_index":1,"part":{"type":"future_reasoning_part"}}"#,
        r#"{"type":"response.reasoning_summary_part.done","output_index":1,"part":{"type":"future_reasoning_part"}}"#,
        r#"{"type":"response.notification.done","payload":{"private":"ignored"}}"#,
        r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"compaction","id":"cmp_1","encrypted_content":"sealed"}}"#,
        r#"{"type":"response.metadata","metrics":{"latency":1}}"#,
        r#"{"type":"response.completed"}"#,
    ];
    let state = super::parse_frames(&stream, crate::ResponseMode::Compact, &mut |_| {})
        .expect("native replay");
    assert!(state.quota_observation.is_some());
    assert_eq!(state.compact_progress_updates, 1);
    assert!(state.single_compaction_item().is_some());
    assert_eq!(state.into_output_items().len(), 1);
}

/// Compatibility tolerance cannot conceal recognized hosted-tool lifecycle or
/// incompatible text/reasoning parts in an otherwise valid native summary.
#[test]
fn native_compaction_replay_rejects_known_tools_and_parts() {
    let mut invalid = ["in_progress", "searching", "completed"]
        .map(|phase| {
            serde_json::json!({"type":format!("response.web_search_call.{phase}"),
            "output_index":0, "item_id":"search_1"})
        })
        .to_vec();
    for event_type in [
        "response.content_part.added",
        "response.content_part.done",
        "response.reasoning_summary_part.added",
        "response.reasoning_summary_part.done",
    ] {
        for part in ["output_text", "refusal", "reasoning_text", "summary_text"] {
            invalid.push(serde_json::json!({"type":event_type, "output_index":0,
                "part":{"type":part,"text":"forbidden"}}));
        }
    }
    for event in invalid {
        let stream = [
            event.to_string(),
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","id":"cmp_1","encrypted_content":"sealed"}}"#.to_owned(),
            r#"{"type":"response.completed"}"#.to_owned(),
        ];
        assert!(
            super::parse_frames(&stream, crate::ResponseMode::Compact, &mut |_| {}).is_err(),
            "recognized incompatible event must reject: {}",
            event["type"]
        );
    }
}

/// Task completion is a non-consuming negative admission signal. Neither live
/// nor finished observations may drain prior-owner semantic or terminal tails.
#[test]
fn reader_completion_check_preserves_queued_owner_tail() {
    let (mut conn, inbound, _outbound) = test_ws_conn();
    let previous = conn.message_read_timing.activate().expect("prior owner");
    let read = conn.message_read_timing.observe();
    assert!(read.is_some());
    drop(previous);
    let text = r#"{"type":"response.completed","response":{"id":"prior-owner"}}"#;
    inbound
        .send_blocking(InboundEvent::Event {
            text: text.into(),
            read,
        })
        .expect("queue prior-owner terminal");
    assert!(!conn.reader_is_finished());
    assert_eq!(conn.inbound_rx.len(), 1);
    conn.reader_abort.abort();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !conn.reader_is_finished() {
        assert!(Instant::now() < deadline, "reader did not finish");
        std::thread::yield_now();
    }
    assert!(conn.reader_is_finished());
    match conn.inbound_rx.try_recv().expect("tail remains queued") {
        InboundEvent::Event {
            text: queued,
            read: queued_read,
        } => {
            assert_eq!(queued.as_str(), text);
            assert!(queued_read.is_some(), "prior-owner sample remains attached");
        }
        _ => panic!("expected untouched prior-owner terminal"),
    }
}

use std::cell::RefCell;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use direct_target_canary::DirectTargetCanary;
use scripted_tcp_server::ScriptedTcpServer;
use test_ca::TestCa;
use test_server::{ServerScript, TestWsServer};

use super::super::build_ws_envelope;
use super::*;

/// A decoded event may establish association before application, but rejected
/// text/reasoning/actionable content must not become an accepted milestone.
#[test]
fn rejected_decoded_event_does_not_record_accepted_timing_milestone() {
    let event = serde_json::json!({
        "type": "response.output_text.delta",
        "output_index": 4096,
        "delta": "rejected",
    });
    let mut trace = private_trace::AttemptTrace::selected_for_capture(
        private_trace::Backend::Codex,
        private_trace::Transport::Websocket,
        true,
    );
    trace.as_mut().expect("trace").record_dispatch();
    observe_associated_timing_milestone(&mut trace, &event, None);
    let timing = trace
        .take()
        .expect("trace")
        .finish_with_timing(private_trace::Outcome::Failed);
    assert!(timing.dispatch_to_first_associated_event_us.is_some());
    assert_eq!(timing.dispatch_to_first_text_delta_us, None);
}

fn outbound_error(result: Result<WsConn, LlmError>) -> tau_provider::OutboundError {
    let error = match result {
        Ok(_) => panic!("expected outbound failure"),
        Err(error) => error,
    };
    match error.root_error() {
        LlmError::Outbound(error) => error.clone(),
        other => panic!("expected typed outbound error, got {other:?}"),
    }
}

fn http_status_zero<T>(result: Result<T, LlmError>) -> String {
    let error = match result {
        Ok(_) => panic!("expected HTTP-status-zero failure"),
        Err(error) => error,
    };
    match error.root_error() {
        LlmError::HttpStatus(0, body) => body.clone(),
        other => panic!("expected HTTP-status-zero failure, got {other:?}"),
    }
}

/// Regression: only the first approved upgrade request-ID header crosses the
/// raw HTTP boundary into opaque failure evidence.
#[test]
fn upgrade_error_extracts_allowlisted_request_id_precedence() {
    let response = path_tungstenite_http::Response::builder()
        .status(503)
        .header("openai-request-id", "req-third")
        .header("request-id", "req-second")
        .header("x-request-id", "req-first")
        .header("x-secret-header", "must-not-cross")
        .body(Some(Vec::new()))
        .expect("upgrade response");
    let error = map_ws_connect_error(tungstenite::Error::Http(Box::new(response)));
    assert_eq!(
        error
            .evidence()
            .and_then(crate::attempt_failure::AttemptFailureEvidence::transport_request_id),
        Some("req-first")
    );
}
use crate::responses::ResponsesMode;
use crate::{NeverAbort, TurnAbortWaker};

/// A warm ChatGPT response must not publish the retired synthesized cache
/// ceiling, because current provider reads can exceed its stale 1024/512 shape.
#[test]
fn warm_anchor_does_not_synthesize_cache_read_ceiling() {
    for compaction in [false, true] {
        let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
        conn.cached_response_anchor = CachedResponseAnchor::new_with_input_tokens(
            "",
            "resp_prev".to_owned(),
            &[],
            Some(2_000),
        )
        .map(Box::new);
        let mut config = test_responses_config();
        config.model_id = "gpt-5.6-sol".to_owned();
        if compaction {
            inbound_tx
                .send_blocking(InboundEvent::Event {
                    read: None,
                    text: r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","summary":"old history","input_items":[]}}"#.to_owned().into(),
                })
                .expect("queue compaction");
        }
        inbound_tx
            .send_blocking(InboundEvent::Event {
                read: None,
                text: r#"{"type":"response.completed","response":{"id":"resp_next","usage":{"input_tokens":2500,"output_tokens":10,"input_tokens_details":{"cached_tokens":1536}}}}"#.to_owned().into(),
            })
            .expect("queue completion");
        let mut fixture = PromptFixture::new();
        fixture
            .context
            .blocks
            .push(tau_proto::ContextBlock::AssistantResponse(
                tau_proto::AssistantResponseBlock {
                    provider_response_id: Some("resp_prev".to_owned()),
                    backend: None,
                    output_items: Vec::new(),
                    usage: None,
                },
            ));
        let result = conn
            .run_turn(
                &config,
                "ap-cache-ceiling",
                &fixture.payload(),
                None,
                &mut NeverAbort,
                &mut |_| {},
                &mut |_| {},
            )
            .expect("completed turn");
        assert_eq!(
            result
                .usage()
                .and_then(|usage| usage.prompt_cache_read_ceiling_tokens),
            None,
        );
    }
}

/// The live compact parser reports private state for repair accounting while
/// returning the completed item only after the full shape validates.
#[test]
fn compact_turn_validates_shape_while_reporting_private_progress() {
    let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: COMPACT_QUOTA_FRAME.into(),
        })
        .expect("queue compact quota");
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","encrypted_content":"opaque"}}"#.into(),
        })
        .expect("queue compact item");
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.completed","response":{"id":"resp_compact","usage":{"input_tokens":4,"output_tokens":2}}}"#.into(),
        })
        .expect("queue compact terminal");
    let fixture = PromptFixture::new();
    let mut observed_semantic_output = false;
    let mut observed_sidecar_pointer = None;
    let result = conn
        .run_compact(
            &test_responses_config(),
            "ap-compact-shape",
            &fixture.payload(),
            None,
            &mut NeverAbort,
            &mut |_| {},
            &mut |state| {
                if let Some(item) = state.single_compaction_item() {
                    observed_semantic_output = true;
                    observed_sidecar_pointer = Some(item.raw_json().as_ptr());
                }
            },
        )
        .expect("valid compact response");
    assert!(conn.cached_response_anchor.is_none());
    assert!(result.quota_observation.is_some());
    assert_eq!(result.compact_progress_updates, 0);

    assert!(
        observed_semantic_output,
        "the pool needs private semantic progress to prohibit replay"
    );
    assert_eq!(
        result.usage().map(|usage| usage.response_received_tokens),
        Some(2),
    );
    let item = result
        .into_single_compaction_item()
        .expect("validated compact item");
    assert_eq!(
        Some(item.raw_json().as_ptr()),
        observed_sidecar_pointer,
        "compact validation must return the original opaque sidecar allocation"
    );
}

/// A malformed live compact response with an id must fail before
/// response-anchor publication, preserving the parser's primary shape
/// rejection.
#[test]
fn compact_anchor_rejects_malformed_output_shape() {
    let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
    for text in [
        r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","encrypted_content":"opaque"}}"#,
        r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"unexpected"}]}}"#,
        r#"{"type":"response.completed","response":{"id":"resp_malformed","usage":{"input_tokens":4,"output_tokens":2}}}"#,
    ] {
        inbound_tx
            .send_blocking(InboundEvent::Event {
                text: text.into(),
                read: None,
            })
            .expect("queue compact event");
    }
    let fixture = PromptFixture::new();
    let error = match conn.run_compact(
        &test_responses_config(),
        "ap-compact-malformed-anchor",
        &fixture.payload(),
        None,
        &mut NeverAbort,
        &mut |_| {},
        &mut |_| {},
    ) {
        Ok(_) => panic!("compact parser accepted extra semantic output"),
        Err(error) => error,
    };

    assert!(
        conn.cached_response_anchor.is_none(),
        "malformed compact output must not publish a response anchor"
    );
    assert!(
        matches!(error, LlmError::InvalidResponse(_)),
        "the malformed terminal must retain its invalid-response classification"
    );
}

/// The live compact transport rejects the inference-only legacy terminal even
/// after receiving an otherwise valid compaction item.
#[test]
fn compact_turn_rejects_response_done_terminal() {
    let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction"}}"#.into(),
        })
        .expect("queue compact item");
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.done"}"#.into(),
        })
        .expect("queue wrong terminal");
    let fixture = PromptFixture::new();
    let error = match conn.run_compact(
        &test_responses_config(),
        "ap-compact-wrong-terminal",
        &fixture.payload(),
        None,
        &mut NeverAbort,
        &mut |_| {},
        &mut |_| {},
    ) {
        Ok(_) => panic!("response.done must be compact-invalid"),
        Err(error) => error,
    };

    assert!(matches!(error, LlmError::InvalidResponse(_)));
}

type TestAbortWakerSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>>;

struct CapturingAbort {
    aborted: Arc<AtomicBool>,
    registered_tx: std_mpsc::Sender<()>,
    waker: TestAbortWakerSlot,
}

impl TurnAbort for CapturingAbort {
    fn is_aborted(&mut self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    fn register_waker(
        &mut self,
        waker: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Box<dyn TurnAbortWaker> {
        *self.waker.lock().expect("waker slot lock") = Some(waker);
        self.registered_tx.send(()).expect("registered receiver");
        Box::new(TestAbortWaker)
    }
}

struct TestAbortWaker;

impl TurnAbortWaker for TestAbortWaker {}

/// Shared-flag abort source used to place cancellation exactly around request
/// serialization.
struct FlagAbort {
    /// Authoritative cancellation state.
    aborted: Arc<AtomicBool>,
}

impl TurnAbort for FlagAbort {
    fn is_aborted(&mut self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    fn register_waker(
        &mut self,
        _waker: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Box<dyn TurnAbortWaker> {
        Box::new(TestAbortWaker)
    }
}

/// Shared trace writer for private dispatch-accounting assertions.
#[derive(Clone, Default)]
struct TraceWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for TraceWriter {
    /// Append one formatted trace fragment.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("trace lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// The in-memory sink has no external buffer.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Test envelope that records serialization and can cancel its owning turn
/// before serialization returns.
struct CancellationSeamEnvelope {
    /// Number of serializer entries.
    serialization_count: Arc<AtomicUsize>,
    /// Cancellation authority shared with the abort source.
    aborted: Arc<AtomicBool>,
    /// Whether serialization should publish cancellation.
    cancel_during_serialization: bool,
}

impl serde::Serialize for CancellationSeamEnvelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.serialization_count.fetch_add(1, Ordering::SeqCst);
        if self.cancel_during_serialization {
            self.aborted.store(true, Ordering::SeqCst);
        }
        serializer.serialize_str("exact-wire")
    }
}

/// A turn canceled before request serialization must retain typed cancellation
/// policy and perform neither serialization, dispatch publication, nor enqueue.
#[test]
fn websocket_enqueue_rejects_cancellation_before_serialization() {
    let aborted = Arc::new(AtomicBool::new(true));
    let serialization_count = Arc::new(AtomicUsize::new(0));
    let envelope = CancellationSeamEnvelope {
        serialization_count: Arc::clone(&serialization_count),
        aborted: Arc::clone(&aborted),
        cancel_during_serialization: false,
    };
    let mut abort = FlagAbort { aborted };
    let mut dispatched = false;
    let mut enqueued = None;

    let error =
        serialize_and_enqueue_envelope(&envelope, &mut abort, &mut |_| dispatched = true, |text| {
            enqueued = Some(text);
            Ok(())
        })
        .expect_err("cancellation must prevent request build");

    assert!(matches!(error, LlmError::Canceled));
    assert_eq!(
        Outcome::dispatch_error(&error, false),
        Outcome::Canceled,
        "pre-dispatch cancellation must not be labeled as a writer failure"
    );
    assert_eq!(error.retry_decision(), None);
    assert_eq!(serialization_count.load(Ordering::SeqCst), 0);
    assert!(!dispatched);
    assert_eq!(enqueued, None);
}

/// The final serialized envelope, including escaping and request controls, owns
/// byte admission. Over-cap requests must publish no dispatch and enqueue no
/// text; equality is admitted and the preceding fitting request grants no
/// exemption.
#[test]
fn websocket_preflight_limits_exact_selected_envelope_bytes() {
    for offset in [-1_isize, 0, 1] {
        let mut envelope = serde_json::json!({
            "type": "response.create",
            "tools": [{"type": "function", "name": "quoted\"tool"}],
            "input": [
                {"role": "user", "content": "é\n\""},
                {"type": "compaction_trigger"}
            ],
            "padding": "",
        });
        let overhead = serde_json::to_string(&envelope).expect("JSON").len();
        let target = MAX_ENCODED_REQUEST_BYTES
            .checked_add_signed(offset)
            .expect("size");
        envelope["padding"] = serde_json::Value::String("x".repeat(target - overhead));
        let mut abort = FlagAbort {
            aborted: Arc::new(AtomicBool::new(false)),
        };
        let mut dispatched = false;
        let mut enqueued = None;
        let result = serialize_and_enqueue_envelope(
            &envelope,
            &mut abort,
            &mut |_| dispatched = true,
            |text| {
                enqueued = Some(text.len());
                Ok(())
            },
        );
        if 0 < offset {
            let error = result.expect_err("oversized envelope");
            assert!(
                matches!(error, LlmError::EncodedMessageTooLarge { bytes, limit }
                if bytes == target && limit == MAX_ENCODED_REQUEST_BYTES)
            );
            assert_eq!(
                error.failure_kind(),
                Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge)
            );
            assert!(error.retry_decision().is_none());
            assert!(!dispatched);
            assert_eq!(enqueued, None);
        } else {
            result.expect("admitted envelope");
            assert!(dispatched);
            assert_eq!(enqueued, Some(target));
        }
    }
}

/// A healthy anchor admits only its actual small delta. When repair selects
/// full replay, that different envelope is checked independently before a
/// second send.
#[test]
fn websocket_preflight_admits_delta_but_rejects_oversized_full_fallback() {
    let message = |text: String| {
        tau_proto::ContextItem::Message(tau_proto::MessageItem {
            provider_content: Vec::new(),
            role: tau_proto::ContextRole::User,
            content: vec![tau_proto::ContentPart::Text { text }],
            phase: None,
            responses_raw_json: None,
        })
    };
    let history = message("x".repeat(MAX_ENCODED_REQUEST_BYTES));
    let anchor =
        CachedResponseAnchor::new("", "resp-old".to_owned(), std::slice::from_ref(&history))
            .expect("anchor");
    let mut fixture = PromptFixture::new();
    fixture.context.blocks = vec![
        tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
            items: vec![history],
        }),
        tau_proto::ContextBlock::AssistantResponse(tau_proto::AssistantResponseBlock {
            provider_response_id: Some("resp-old".to_owned()),
            backend: None,
            output_items: vec![],
            usage: None,
        }),
        tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
            items: vec![message("small delta".to_owned())],
        }),
    ];
    let config = test_responses_config();
    let request = fixture.payload();
    let delta = build_ws_envelope(&config, &request, Some(&anchor), None);
    let full = build_ws_envelope(&config, &request, None, None);
    assert_eq!(
        serde_json::to_value(&delta).expect("delta")["previous_response_id"],
        "resp-old"
    );
    let mut dispatches = 0;
    let mut sends = 0;
    serialize_and_enqueue_envelope(&delta, &mut NeverAbort, &mut |_| dispatches += 1, |_| {
        sends += 1;
        Ok(())
    })
    .expect("small selected delta");
    let error =
        serialize_and_enqueue_envelope(&full, &mut NeverAbort, &mut |_| dispatches += 1, |_| {
            sends += 1;
            Ok(())
        })
        .expect_err("selected full fallback");
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge)
    );
    assert_eq!(dispatches, 1, "earlier dispatch evidence remains");
    assert_eq!(sends, 1);
}

/// Cancellation published by request serialization must win at the final
/// pre-enqueue check without changing terminal or retry classification.
#[test]
fn websocket_enqueue_rechecks_cancellation_after_serialization() {
    let aborted = Arc::new(AtomicBool::new(false));
    let serialization_count = Arc::new(AtomicUsize::new(0));
    let envelope = CancellationSeamEnvelope {
        serialization_count: Arc::clone(&serialization_count),
        aborted: Arc::clone(&aborted),
        cancel_during_serialization: true,
    };
    let mut abort = FlagAbort { aborted };
    let mut dispatched = false;
    let mut enqueued = None;

    let error =
        serialize_and_enqueue_envelope(&envelope, &mut abort, &mut |_| dispatched = true, |text| {
            enqueued = Some(text);
            Ok(())
        })
        .expect_err("post-serialization cancellation must prevent enqueue");

    assert!(matches!(error, LlmError::Canceled));
    assert_eq!(error.retry_decision(), None);
    assert_eq!(serialization_count.load(Ordering::SeqCst), 1);
    assert!(!dispatched);
    assert_eq!(enqueued, None);
}

/// Cancellation published by the about-to-dispatch callback must prevent
/// private wire-dispatch accounting and the writer handoff.
#[test]
fn websocket_enqueue_rechecks_cancellation_after_dispatch_callback() {
    let aborted = Arc::new(AtomicBool::new(false));
    let serialization_count = Arc::new(AtomicUsize::new(0));
    let envelope = CancellationSeamEnvelope {
        serialization_count: Arc::clone(&serialization_count),
        aborted: Arc::clone(&aborted),
        cancel_during_serialization: false,
    };
    let mut abort = FlagAbort {
        aborted: Arc::clone(&aborted),
    };
    let dispatch_count = Arc::new(AtomicUsize::new(0));
    let mut enqueued = None;
    let output = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .without_time()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();

    let error = tracing::subscriber::with_default(subscriber, || {
        let mut trace = private_trace::AttemptTrace::selected(
            private_trace::Backend::Codex,
            private_trace::Transport::Websocket,
        );
        let error = serialize_and_enqueue_envelope_observed(
            &envelope,
            &mut abort,
            &mut |_| {
                dispatch_count.fetch_add(1, Ordering::SeqCst);
                aborted.store(true, Ordering::SeqCst);
            },
            &mut trace,
            |text| {
                enqueued = Some(text);
                Ok(())
            },
        )
        .expect_err("callback cancellation must prevent enqueue");
        trace
            .take()
            .expect("enabled trace")
            .finish(private_trace::Outcome::Canceled);
        error
    });

    assert!(matches!(error, LlmError::Canceled));
    assert_eq!(error.retry_decision(), None);
    assert_eq!(serialization_count.load(Ordering::SeqCst), 1);
    assert_eq!(dispatch_count.load(Ordering::SeqCst), 1);
    assert_eq!(enqueued, None);
    let trace =
        String::from_utf8(output.0.lock().expect("trace lock").clone()).expect("UTF-8 trace");
    assert!(trace.contains("dispatch_count=0"), "{trace}");
}

/// A live turn must preserve the serializer's exact bytes and publish dispatch
/// exactly once immediately before the sole enqueue.
#[test]
fn websocket_enqueue_preserves_live_request_bytes_and_order() {
    let aborted = Arc::new(AtomicBool::new(false));
    let serialization_count = Arc::new(AtomicUsize::new(0));
    let envelope = CancellationSeamEnvelope {
        serialization_count: Arc::clone(&serialization_count),
        aborted: Arc::clone(&aborted),
        cancel_during_serialization: false,
    };
    let mut abort = FlagAbort { aborted };
    let events = RefCell::new(Vec::new());

    serialize_and_enqueue_envelope(
        &envelope,
        &mut abort,
        &mut |_| events.borrow_mut().push(("dispatch", String::new())),
        |text| {
            events.borrow_mut().push(("enqueue", text));
            Ok(())
        },
    )
    .expect("live request must enqueue");

    assert_eq!(serialization_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        events.into_inner(),
        [
            ("dispatch", String::new()),
            ("enqueue", "\"exact-wire\"".to_owned()),
        ]
    );
}

/// The production response path must preserve correlated debug capture while
/// callback cancellation suppresses private dispatch and writer-channel
/// enqueue.
#[test]
fn websocket_response_callback_cancellation_preserves_capture_without_enqueue() {
    let (mut conn, _inbound_tx, mut outbound_rx) = test_ws_conn();
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let mut request = fixture.payload();
    request.debug_provider_requests = true;
    let mut correlation =
        path_crate_attempt_failure::AttemptCaptureCorrelation::new(crate::LogicalAttempt::new(7));
    let dispatch = correlation.next_dispatch();
    let aborted = Arc::new(AtomicBool::new(false));
    let mut abort = FlagAbort {
        aborted: Arc::clone(&aborted),
    };
    let mut captures = Vec::new();
    let dispatch_count = Arc::new(AtomicUsize::new(0));

    let error = match conn.run_response_with_capture_submit(
        &config,
        "ap-cancel-after-build",
        &request,
        Some(dispatch),
        ResponseMode::Ordinary,
        &mut abort,
        &mut |_| {
            dispatch_count.fetch_add(1, Ordering::SeqCst);
            aborted.store(true, Ordering::SeqCst);
        },
        &mut |_| {},
        |submitted| captures.push(submitted),
    ) {
        Ok(_) => panic!("callback cancellation must prevent enqueue"),
        Err(error) => error,
    };

    assert!(matches!(error, LlmError::Canceled));
    assert_eq!(error.retry_decision(), None);
    assert_eq!(dispatch_count.load(Ordering::SeqCst), 1);
    assert!(matches!(
        outbound_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(captures.len(), 2);
    let capture = &captures[0];
    let metadata: serde_json::Value =
        serde_json::from_slice(capture.json()).expect("capture metadata");
    assert_eq!(metadata["logical_attempt"], 7);
    assert!(metadata["wire_dispatch_index"].is_null());
    let response: serde_json::Value =
        serde_json::from_slice(captures[1].json()).expect("received response");
    assert_eq!(response["record_kind"], "received_response");
    assert_eq!(response["outcome"], "canceled");
    assert_eq!(response["capture_complete"], false);
    assert_eq!(response["received_events"], 0);
    assert!(response["wire_dispatch_index"].is_null());
}

/// The approved dispatch boundary observes attempted enqueue, not acceptance:
/// a closed writer retains index one in scalar and exact request evidence.
#[test]
fn closed_writer_is_one_attempted_dispatch_without_acceptance() {
    closed_writer_capture(false);
    closed_writer_capture(true);
}

/// Both supported operation kinds use the identical attempted-enqueue boundary.
fn closed_writer_capture(compact: bool) {
    let (mut conn, _inbound_tx, outbound_rx) = test_ws_conn();
    drop(outbound_rx);
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let mut request = fixture.payload();
    request.debug_provider_requests = true;
    let diagnostic =
        CacheAttempt::new("closed-writer", &request, 1, true).expect("durable attempt");
    let diagnostic = Arc::new(if compact {
        diagnostic.standalone_compaction()
    } else {
        diagnostic
    });
    let mut correlation =
        path_crate_attempt_failure::AttemptCaptureCorrelation::new(crate::LogicalAttempt::new(1));
    correlation.diagnostic = Some(Arc::clone(&diagnostic));
    let dispatch = correlation.next_dispatch();
    let mut raw = Vec::new();
    let (result, rows) = cache_capture_tests::capture(|| {
        conn.run_response_with_capture_submit(
            &config,
            "closed-writer",
            &request,
            Some(dispatch),
            if compact {
                ResponseMode::Compact
            } else {
                ResponseMode::Ordinary
            },
            &mut NeverAbort,
            &mut |_| {},
            &mut |_| {},
            |capture| raw.push(capture),
        )
    });
    let error = match result {
        Ok(_) => panic!("writer cannot accept the request"),
        Err(error) => error,
    };
    assert_eq!(
        Outcome::dispatch_error(&error, true),
        Outcome::RequestSendFailure,
        "a reached but closed writer handoff is an actual send failure"
    );
    assert_eq!(diagnostic.dispatch_count(), 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["wire_dispatch_index"], 1);
    assert_eq!(raw.len(), 2);
    let raw = &raw[0];
    let raw: serde_json::Value = serde_json::from_slice(raw.json()).expect("raw metadata");
    assert_eq!(raw["wire_dispatch_index"], 1);
    assert_eq!(raw["attempt_id"], rows[0]["attempt_id"]);
    assert_eq!(
        rows[0]["operation"],
        if compact {
            "standalone_compaction"
        } else {
            "inference"
        }
    );
}

/// The production response path must submit correlated debug capture, publish
/// dispatch before the actual enqueue, and preserve the exact live wire bytes.
#[test]
fn websocket_response_live_path_preserves_capture_enqueue_bytes_and_order() {
    let (mut conn, inbound_tx, mut outbound_rx) = test_ws_conn();
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.completed","response":{"id":"resp-live"}}"#
                .to_owned()
                .into(),
        })
        .expect("queue completion");
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let mut request = fixture.payload();
    request.debug_provider_requests = true;
    let expected = serde_json::to_string(&build_ws_envelope(&config, &request, None, None))
        .expect("wire JSON");
    let mut correlation =
        path_crate_attempt_failure::AttemptCaptureCorrelation::new(crate::LogicalAttempt::new(9));
    let dispatch = correlation.next_dispatch();
    let events = RefCell::new(Vec::new());
    let mut abort = NeverAbort;

    conn.run_response_with_capture_submit(
        &config,
        "ap-live-enqueue",
        &request,
        Some(dispatch),
        ResponseMode::Ordinary,
        &mut abort,
        &mut |_| {
            assert!(matches!(
                outbound_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            events.borrow_mut().push("dispatch");
        },
        &mut |_| {},
        |capture| {
            let metadata: serde_json::Value =
                serde_json::from_slice(capture.json()).expect("capture metadata");
            assert_eq!(metadata["logical_attempt"], 9);
            assert_eq!(metadata["wire_dispatch_index"], 1);
            events.borrow_mut().push("capture");
        },
    )
    .expect("live response completes");

    let WsCommand::SendText(enqueued, identity) = outbound_rx.try_recv().expect("writer enqueue");
    assert_eq!(enqueued, expected);
    assert!(
        identity.is_some(),
        "private request capture selects a baseline"
    );
    events.borrow_mut().push("enqueue");
    assert_eq!(
        events.into_inner(),
        ["dispatch", "capture", "capture", "enqueue"],
        "exact capture follows attempted enqueue; dispatch notification still precedes enqueue"
    );
}

/// Synthetic abort source that becomes canceled after a fixed number of checks.
struct AbortAfterChecks {
    /// Number of initial negative cancellation checks.
    remaining_false: usize,
}

impl TurnAbort for AbortAfterChecks {
    fn is_aborted(&mut self) -> bool {
        if self.remaining_false == 0 {
            true
        } else {
            self.remaining_false -= 1;
            false
        }
    }

    fn register_waker(
        &mut self,
        _waker: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Box<dyn TurnAbortWaker> {
        Box::new(TestAbortWaker)
    }
}

/// Test-only abort source that becomes canceled only at receive-owner waker
/// registration.
struct AbortOnWakerRegistration {
    /// Authoritative cancellation state read without side effects.
    aborted: Arc<AtomicBool>,
    /// Records that the receive owner registered its wake callback.
    registered: Arc<AtomicBool>,
}

impl TurnAbort for AbortOnWakerRegistration {
    fn is_aborted(&mut self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    fn register_waker(
        &mut self,
        waker: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Box<dyn TurnAbortWaker> {
        self.registered.store(true, Ordering::SeqCst);
        self.aborted.store(true, Ordering::SeqCst);
        waker();
        Box::new(TestAbortWaker)
    }
}

fn test_ws_conn() -> (WsConn, InboundSender, UnboundedReceiver<WsCommand>) {
    test_ws_conn_with_inbound_capacity(16)
}

fn test_ws_conn_with_inbound_capacity(
    capacity: usize,
) -> (WsConn, InboundSender, UnboundedReceiver<WsCommand>) {
    let (outbound_tx, _outbound_rx) = mpsc::unbounded_channel();
    let (inbound_tx, inbound_rx) = mpsc::channel(capacity);
    let inbound_control = Arc::new(InboundControl::new());
    let inbound_sender = InboundSender {
        tx: inbound_tx,
        control: Arc::clone(&inbound_control),
    };
    let runtime = ws_runtime::handle();
    let reader_abort = runtime.spawn(std::future::pending::<()>()).abort_handle();
    let writer_abort = runtime.spawn(std::future::pending::<()>()).abort_handle();
    (
        WsConn {
            reported_window: None,
            message_read_timing: Arc::default(),
            diagnostic_epoch: Some(999),
            outbound_tx,
            inbound_rx,
            inbound_control,
            reader_abort,
            writer_abort,
            opened_at: Instant::now(),
            bearer: "test-token".to_owned(),
            cached_response_anchor: None,
            prewarm_baseline: None,
            carried_response_bytes: 0,
        },
        inbound_sender,
        _outbound_rx,
    )
}

fn test_responses_config() -> ResponsesConfig {
    ResponsesConfig {
        application_idle_timeout: DEFAULT_PROVIDER_STREAM_IDLE_TIMEOUT,
        profile_namespace: tau_proto::ProviderName::new("chatgpt"),
        mode: ResponsesMode::Standard,
        base_url: "https://chatgpt.com/backend-api".to_owned(),
        api_key: "test-token".to_owned(),
        model_id: "gpt-test".to_owned(),
        raw_context_window: tau_proto::TokenCount::new(128_000),
        account_id: None,
        supports_reasoning_effort: true,
        supports_reasoning_summary: true,
        supports_verbosity: true,
        supports_encrypted_reasoning: true,
        supports_compaction: true,
        forwarded_socket: None,
        supports_prompt_cache_key: true,
    }
}

/// Private ChatGPT/Codex upgrades must keep their stable provider cache/thread
/// identity while excluding public OpenAI cache-control fields from the wire.
#[test]
fn private_upgrade_keeps_cache_thread_identity_without_public_cache_controls() {
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let payload = fixture.payload();
    let cache_key = payload.prompt_cache_key(&config.base_url, config.mode);

    let upgrade = build_request(&config, &cache_key).expect("private upgrade request");
    assert_eq!(
        upgrade
            .headers()
            .get("session-id")
            .expect("session id")
            .to_str()
            .expect("ASCII session id"),
        cache_key
    );
    assert_eq!(
        upgrade
            .headers()
            .get("thread-id")
            .expect("thread id")
            .to_str()
            .expect("ASCII thread id"),
        cache_key
    );

    let envelope =
        serde_json::to_value(build_ws_envelope(&config, &payload, None, None)).expect("wire JSON");
    assert_eq!(envelope["prompt_cache_key"], cache_key);
    assert!(envelope.get("previous_response_id").is_none());
    assert!(envelope.get("prompt_cache_options").is_none());
    assert!(envelope.get("prompt_cache_retention").is_none());
}

fn padded_json(json: &str, len: usize) -> String {
    assert!(json.len() <= len);
    let mut padded = String::with_capacity(len);
    padded.push_str(json);
    padded.extend(std::iter::repeat_n(' ', len - json.len()));
    padded
}

fn run_local_resource_script(script: ServerScript) -> (Result<StreamState, LlmError>, bool, bool) {
    let server = TestWsServer::spawn(script);
    let mut config = test_responses_config();
    config.base_url = server.base_url();
    let fixture = PromptFixture::new();
    let mut abort = NeverAbort;
    let mut conn = WsConn::connect(
        &config,
        "thread-resource",
        &crate::test_network_policy(),
        &mut abort,
    )
    .expect("connect resource-test WebSocket");
    let result = conn.run_turn(
        &config,
        "ap-resource",
        &fixture.payload(),
        None,
        &mut abort,
        &mut |_| {},
        &mut |_| {},
    );
    server.wait_for_request();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !(conn.reader_abort.is_finished() && conn.writer_abort.is_finished())
        && Instant::now() < deadline
    {
        std::thread::yield_now();
    }
    let retired = (
        conn.reader_abort.is_finished(),
        conn.writer_abort.is_finished(),
    );
    drop(conn);
    server.join();
    (result, retired.0, retired.1)
}

/// The live turn owner semantically decodes and lexically indexes each frame
/// once while preserving an opaque replay sidecar exactly.
#[test]
fn live_turn_decodes_each_frame_once_and_preserves_opaque_sidecar() {
    let raw_item = r#"{ "type":"compaction", "summary":{"n":1.2300} }"#;
    let item_event =
        format!(r#"{{"type":"response.output_item.done","output_index":0,"item":{raw_item}}}"#);
    let quota = r#"{"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":12.5,"window_minutes":300,"reset_at":1700000000}}}"#.to_owned();
    let terminal = r#"{"type":"response.completed","response":{"id":"once"}}"#.to_owned();
    crate::decoded_event::reset_test_counts();
    let state = run_local_resource_script(ServerScript::Frames(vec![quota, item_event, terminal]))
        .0
        .expect("live turn");
    assert_eq!(crate::decoded_event::test_counts(), (3, 3));
    assert!(state.quota_observation.is_some());
    let Some(OutputItemAccumulator::Compaction(Some(item))) = state.output_items.first() else {
        panic!("opaque compaction output");
    };
    assert_eq!(item.raw_json(), raw_item);
}

/// Ensures plain WebSocket traffic uses an HTTP proxy's absolute-form upgrade,
/// carries the shared HTTP response-coding policy, and offers no WebSocket
/// extension while avoiding a direct target connection.
#[test]
fn websocket_upgrade_uses_selected_http_proxy_absolute_form() {
    use std::io::Write;

    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("proxy listener");
    let address = listener.local_addr().expect("proxy address");
    let (request_tx, request_rx) = std_mpsc::channel();
    let proxy = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("proxy connection");
        let mut request = Vec::new();
        let mut byte = [0_u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).expect("upgrade request");
            request.push(byte[0]);
            assert!(request.len() < 32 * 1024, "upgrade head is bounded");
        }
        let request_text = String::from_utf8(request).expect("ASCII upgrade");
        let key = request_text
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim())
                })
            })
            .expect("websocket key");
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        write!(
            stream,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .expect("upgrade response");
        stream.flush().expect("flush upgrade");
        request_tx.send(request_text).expect("request capture");
    });
    let environment = path_std_collections::BTreeMap::from([(
        "http_proxy".to_owned(),
        format!("http://{address}"),
    )]);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(environment, None);
    let mut config = test_responses_config();
    config.base_url = "http://unresolvable.invalid/backend-api".to_owned();
    let mut abort = NeverAbort;
    let connection = WsConn::connect(&config, "thread-proxy", &network, &mut abort)
        .expect("proxied WebSocket upgrade");
    drop(connection);
    let request = request_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("captured request");
    assert!(
        request.starts_with(
            "GET http://unresolvable.invalid/backend-api/codex/responses HTTP/1.1\r\n"
        ),
        "request was {request:?}",
    );
    assert!(
        request
            .lines()
            .any(|line| line.eq_ignore_ascii_case("accept-encoding: zstd,gzip")),
        "upgrade must carry the shared HTTP response-coding policy: {request:?}"
    );
    assert!(
        !request.lines().any(|line| {
            line.split_once(':')
                .is_some_and(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-extensions"))
        }),
        "HTTP response decoding must not offer WebSocket PMCE: {request:?}"
    );
    proxy.join().expect("proxy thread");
}

/// Ensures a proxy cannot negotiate an extension the client did not request.
#[test]
fn websocket_upgrade_rejects_unsolicited_proxy_extension() {
    use std::io::Write;

    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("proxy listener");
    let address = listener.local_addr().expect("proxy address");
    let proxy = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("proxy connection");
        let request = read_http_head(&mut stream);
        let key = request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim())
                })
            })
            .expect("websocket key");
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        write!(
            stream,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
        )
        .expect("upgrade response");
    });
    let network = tau_provider::OutboundNetworkPolicy::from_environment(
        path_std_collections::BTreeMap::from([(
            "http_proxy".to_owned(),
            format!("http://{address}"),
        )]),
        None,
    );
    let mut config = test_responses_config();
    config.base_url = "http://unresolvable.invalid/backend-api".to_owned();
    let mut abort = NeverAbort;
    let error = outbound_error(WsConn::connect(
        &config,
        "thread-extension",
        &network,
        &mut abort,
    ));
    assert_eq!(error.route(), tau_provider::OutboundRouteKind::Proxy);
    assert_eq!(error.phase(), tau_provider::OutboundPhase::Request);
    assert_eq!(error.kind(), tau_provider::OutboundErrorKind::Protocol);
    proxy.join().expect("proxy thread");
}

/// Ensures a direct target cannot negotiate an extension the client did not
/// request.
#[test]
fn websocket_upgrade_rejects_unsolicited_target_extension() {
    use std::io::Write;

    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("target listener");
    let address = listener.local_addr().expect("target address");
    let target = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("target connection");
        let request = read_http_head(&mut stream);
        let key = request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim())
                })
            })
            .expect("websocket key");
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        write!(
            stream,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
        )
        .expect("upgrade response");
    });
    let network = crate::test_network_policy();
    let mut config = test_responses_config();
    config.base_url = format!("http://{address}/backend-api");
    let mut abort = NeverAbort;
    let error = outbound_error(WsConn::connect(
        &config,
        "thread-extension",
        &network,
        &mut abort,
    ));
    assert_eq!(error.route(), tau_provider::OutboundRouteKind::Direct);
    assert_eq!(error.phase(), tau_provider::OutboundPhase::Request);
    assert_eq!(error.kind(), tau_provider::OutboundErrorKind::Protocol);
    target.join().expect("target thread");
}

/// Ensures a direct target cannot select a WebSocket subprotocol the client did
/// not offer.
#[test]
fn websocket_upgrade_rejects_unsolicited_target_subprotocol() {
    use std::io::Write;

    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("target listener");
    let address = listener.local_addr().expect("target address");
    let target = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("target connection");
        let request = read_http_head(&mut stream);
        let key = request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim())
                })
            })
            .expect("websocket key");
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        write!(
            stream,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: unoffered\r\n\r\n"
        )
        .expect("upgrade response");
    });
    let network = crate::test_network_policy();
    let mut config = test_responses_config();
    config.base_url = format!("http://{address}/backend-api");
    let mut abort = NeverAbort;
    let error = outbound_error(WsConn::connect(
        &config,
        "thread-subprotocol",
        &network,
        &mut abort,
    ));
    assert_eq!(error.route(), tau_provider::OutboundRouteKind::Direct);
    assert_eq!(error.phase(), tau_provider::OutboundPhase::Request);
    assert_eq!(error.kind(), tau_provider::OutboundErrorKind::Protocol);
    target.join().expect("target thread");
}

/// Ensures secure WebSocket traffic uses CONNECT, performs target TLS with the
/// additive custom CA, and sends provider credentials only inside the tunnel.
#[test]
fn secure_websocket_proxy_connects_before_target_tls_and_upgrade() {
    use std::io::Write;

    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA params");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_key = rcgen::KeyPair::generate().expect("CA key");
    let ca = ca_params.self_signed(&ca_key).expect("CA certificate");
    let leaf_key = rcgen::KeyPair::generate().expect("leaf key");
    let leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .expect("leaf params")
        .signed_by(&leaf_key, &ca, &ca_key)
        .expect("leaf certificate");
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        path_rustls_crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("target TLS versions")
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        path_rustls_pki_types::PrivateKeyDer::Pkcs8(
            path_rustls_pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
        ),
    )
    .expect("target TLS");
    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("proxy listener");
    let address = listener.local_addr().expect("proxy address");
    let (capture_tx, capture_rx) = std_mpsc::channel();
    let proxy = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("proxy connection");
        let connect = read_http_head(&mut socket);
        assert!(
            connect.starts_with("CONNECT localhost:4443 HTTP/1.1\r\n"),
            "CONNECT was {connect:?}",
        );
        assert!(
            !connect
                .to_ascii_lowercase()
                .contains("authorization: bearer"),
            "target credential escaped into CONNECT"
        );
        socket
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .expect("CONNECT response");
        let connection =
            rustls::ServerConnection::new(Arc::new(tls)).expect("target TLS connection");
        let mut tunnel = rustls::StreamOwned::new(connection, socket);
        let upgrade = read_http_head(&mut tunnel);
        let key = upgrade
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim())
                })
            })
            .expect("websocket key");
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        write!(
            tunnel,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .expect("upgrade response");
        tunnel.flush().expect("flush upgrade");
        capture_tx.send((connect, upgrade)).expect("capture");
    });
    let directory = tempfile::tempdir().expect("CA directory");
    let ca_path = directory.path().join("ca.pem");
    std::fs::write(&ca_path, ca.pem()).expect("write CA");
    let environment = path_std_collections::BTreeMap::from([(
        "https_proxy".to_owned(),
        format!("http://{address}"),
    )]);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(environment, Some(ca_path));
    let mut config = test_responses_config();
    config.base_url = "https://localhost:4443/backend-api".to_owned();
    let mut abort = NeverAbort;
    let connection = WsConn::connect(&config, "thread-connect", &network, &mut abort)
        .expect("tunneled secure WebSocket");
    drop(connection);
    let (_, upgrade) = capture_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("captured tunnel");
    assert!(
        upgrade.starts_with("GET /backend-api/codex/responses HTTP/1.1\r\n"),
        "upgrade was {upgrade:?}",
    );
    assert!(upgrade.contains("authorization: Bearer test-token"));
    proxy.join().expect("proxy thread");
}

/// Ensures WSS through an HTTPS proxy performs proxy TLS, one authenticated
/// CONNECT, target TLS, and WebSocket upgrade without leaking either layer's
/// credentials into the other.
#[test]
fn secure_websocket_through_https_proxy_uses_nested_tls_and_scoped_auth() {
    use std::io::Write;

    let proxy_ca = TestCa::new();
    let target_ca = TestCa::new();
    let proxy_tls = proxy_ca.server_config("localhost");
    let target_tls = target_ca.server_config("localhost");
    let proxy = ScriptedTcpServer::spawn(move |socket| {
        let outer =
            rustls::ServerConnection::new(Arc::new(proxy_tls)).expect("proxy TLS connection");
        let mut outer = rustls::StreamOwned::new(outer, socket);
        let connect = read_http_head(&mut outer);
        outer
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .expect("CONNECT response");
        let inner =
            rustls::ServerConnection::new(Arc::new(target_tls)).expect("target TLS connection");
        let mut inner = rustls::StreamOwned::new(inner, outer);
        let upgrade = read_http_head(&mut inner);
        let key = upgrade
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim())
                })
            })
            .expect("WebSocket key");
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        write!(
            inner,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .expect("upgrade response");
        inner.flush().expect("flush upgrade");
        (connect, upgrade)
    });
    let address = proxy.address();
    let directory = tempfile::tempdir().expect("CA directory");
    let ca_path = directory.path().join("nested-ca.pem");
    std::fs::write(&ca_path, format!("{}\n{}", proxy_ca.pem(), target_ca.pem()))
        .expect("write CA bundle");
    let environment = path_std_collections::BTreeMap::from([(
        "https_proxy".to_owned(),
        format!("https://proxy-user:proxy-pass@localhost:{}", address.port()),
    )]);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(environment, Some(ca_path));
    let mut config = test_responses_config();
    config.base_url = "https://localhost:4444/backend-api".to_owned();
    let mut abort = NeverAbort;
    let connection = WsConn::connect(&config, "thread-nested", &network, &mut abort)
        .expect("nested TLS WebSocket");
    drop(connection);
    let (connect, upgrade) = proxy.finish();
    assert!(connect.starts_with("CONNECT localhost:4444 HTTP/1.1\r\n"));
    assert_eq!(
        connect
            .lines()
            .filter(|line| line
                .to_ascii_lowercase()
                .starts_with("proxy-authorization:"))
            .collect::<Vec<_>>(),
        ["Proxy-Authorization: Basic cHJveHktdXNlcjpwcm94eS1wYXNz"]
    );
    assert!(!connect.contains("test-token"));
    assert!(upgrade.starts_with("GET /backend-api/codex/responses HTTP/1.1\r\n"));
    assert!(upgrade.contains("authorization: Bearer test-token\r\n"));
    assert!(
        !upgrade
            .to_ascii_lowercase()
            .contains("proxy-authorization:")
    );
}

/// Ensures an untrusted HTTPS proxy certificate fails before CONNECT and never
/// reaches the otherwise available direct WSS target.
#[test]
fn wss_proxy_tls_failure_has_no_direct_fallback() {
    let target = DirectTargetCanary::new();
    let proxy_ca = TestCa::new();
    let proxy_tls = proxy_ca.server_config("localhost");
    let proxy = ScriptedTcpServer::spawn(move |socket| {
        let connection =
            rustls::ServerConnection::new(Arc::new(proxy_tls)).expect("proxy TLS connection");
        let mut stream = rustls::StreamOwned::new(connection, socket);
        let mut byte = [0_u8; 1];
        let _ = stream.read(&mut byte);
    });
    let address = proxy.address();
    let environment = path_std_collections::BTreeMap::from([(
        "https_proxy".to_owned(),
        format!("https://proxy-user:proxy-pass@localhost:{}", address.port()),
    )]);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(environment, None);
    let mut config = test_responses_config();
    config.base_url = target.base_url();
    let mut abort = NeverAbort;
    let error = outbound_error(WsConn::connect(
        &config,
        "thread-proxy-tls",
        &network,
        &mut abort,
    ));
    assert_eq!(error.route(), tau_provider::OutboundRouteKind::Proxy);
    assert_eq!(error.phase(), tau_provider::OutboundPhase::Proxy);
    assert_eq!(error.kind(), tau_provider::OutboundErrorKind::Transport);
    let projection = format!("{error:?} {error}");
    for canary in ["proxy-user", "proxy-pass", "localhost", "test-token"] {
        assert!(
            !projection.contains(canary),
            "leaked {canary}: {projection}"
        );
    }
    proxy.finish();
    target.assert_untouched();
}

/// Ensures a hidden CONNECT rejection remains generic Proxy/Transport and does
/// not trigger a direct WSS fallback, preserving the approved reqwest boundary.
#[test]
fn wss_connect_rejection_is_generic_and_has_no_direct_fallback() {
    use std::io::Write;

    let target = DirectTargetCanary::new();
    let authority = target.authority();
    let proxy = ScriptedTcpServer::spawn(move |mut stream| {
        let connect = read_http_head(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .expect("CONNECT rejection");
        connect
    });
    let address = proxy.address();
    let environment = path_std_collections::BTreeMap::from([(
        "https_proxy".to_owned(),
        format!("http://proxy-user:proxy-pass@{address}"),
    )]);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(environment, None);
    let mut config = test_responses_config();
    config.base_url = target.base_url();
    let mut abort = NeverAbort;
    let error = outbound_error(WsConn::connect(
        &config,
        "thread-connect-reject",
        &network,
        &mut abort,
    ));
    assert_eq!(error.route(), tau_provider::OutboundRouteKind::Proxy);
    assert_eq!(error.phase(), tau_provider::OutboundPhase::Proxy);
    assert_eq!(error.kind(), tau_provider::OutboundErrorKind::Transport);
    let connect = proxy.finish();
    assert!(connect.starts_with(&format!("CONNECT {authority} HTTP/1.1\r\n")));
    assert_eq!(
        connect
            .lines()
            .filter(|line| line
                .to_ascii_lowercase()
                .starts_with("proxy-authorization:"))
            .collect::<Vec<_>>(),
        ["Proxy-Authorization: Basic cHJveHktdXNlcjpwcm94eS1wYXNz"]
    );
    assert!(!connect.contains("test-token"));
    target.assert_untouched();
}

/// Ensures inner target TLS rejection after a successful CONNECT remains a
/// redacted generic proxy transport failure and cannot fall back direct.
#[test]
fn wss_target_tls_failure_has_no_direct_fallback() {
    use std::io::Write;

    let target = DirectTargetCanary::new();
    let authority = target.authority();
    let target_ca = TestCa::new();
    let target_tls = target_ca.server_config("localhost");
    let proxy = ScriptedTcpServer::spawn(move |mut socket| {
        let connect = read_http_head(&mut socket);
        socket
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .expect("CONNECT response");
        let connection =
            rustls::ServerConnection::new(Arc::new(target_tls)).expect("target TLS connection");
        let mut tunnel = rustls::StreamOwned::new(connection, socket);
        let mut byte = [0_u8; 1];
        let _ = tunnel.read(&mut byte);
        connect
    });
    let address = proxy.address();
    let environment = path_std_collections::BTreeMap::from([(
        "https_proxy".to_owned(),
        format!("http://{address}"),
    )]);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(environment, None);
    let mut config = test_responses_config();
    config.base_url = target.base_url();
    let mut abort = NeverAbort;
    let error = outbound_error(WsConn::connect(
        &config,
        "thread-target-tls",
        &network,
        &mut abort,
    ));
    assert_eq!(error.route(), tau_provider::OutboundRouteKind::Proxy);
    assert_eq!(error.phase(), tau_provider::OutboundPhase::Proxy);
    assert_eq!(error.kind(), tau_provider::OutboundErrorKind::Transport);
    let projection = format!("{error:?} {error}");
    assert!(!projection.contains("localhost"));
    assert!(!projection.contains("test-token"));
    let connect = proxy.finish();
    assert!(connect.starts_with(&format!("CONNECT {authority} HTTP/1.1\r\n")));
    target.assert_untouched();
}

/// Ensures a target-authored WebSocket upgrade failure after successful CONNECT
/// never causes a direct transport fallback.
#[test]
fn wss_upgrade_failure_has_no_direct_fallback() {
    use std::io::Write;

    let target = DirectTargetCanary::new();
    let target_ca = TestCa::new();
    let target_tls = target_ca.server_config("localhost");
    let proxy = ScriptedTcpServer::spawn(move |mut socket| {
        let _connect = read_http_head(&mut socket);
        socket
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .expect("CONNECT response");
        let connection =
            rustls::ServerConnection::new(Arc::new(target_tls)).expect("target TLS connection");
        let mut tunnel = rustls::StreamOwned::new(connection, socket);
        let upgrade = read_http_head(&mut tunnel);
        tunnel
            .write_all(
                b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .expect("upgrade rejection");
        upgrade
    });
    let address = proxy.address();
    let directory = tempfile::tempdir().expect("CA directory");
    let ca_path = directory.path().join("target-ca.pem");
    std::fs::write(&ca_path, target_ca.pem()).expect("write target CA");
    let environment = path_std_collections::BTreeMap::from([(
        "https_proxy".to_owned(),
        format!("http://{address}"),
    )]);
    let network = tau_provider::OutboundNetworkPolicy::from_environment(environment, Some(ca_path));
    let mut config = test_responses_config();
    config.base_url = target.base_url();
    let mut abort = NeverAbort;
    assert!(matches!(
        WsConn::connect(&config, "thread-upgrade-fail", &network, &mut abort),
        Err(LlmError::WsUpgradeRequired)
    ));
    let upgrade = proxy.finish();
    assert!(upgrade.starts_with("GET /backend-api/codex/responses HTTP/1.1\r\n"));
    assert!(upgrade.contains("authorization: Bearer test-token\r\n"));
    target.assert_untouched();
}

fn read_http_head(stream: &mut impl Read) -> String {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).expect("HTTP head");
        head.push(byte[0]);
        assert!(head.len() < 32 * 1024, "HTTP head is bounded");
    }
    String::from_utf8(head).expect("ASCII HTTP head")
}

/// Mutable credential/account header failures retry as auth/config and a
/// corrected profile builds successfully on the next attempt.
#[test]
fn mutable_ws_header_configuration_can_be_repaired() {
    for invalid_account in [false, true] {
        let mut config = test_responses_config();
        if invalid_account {
            config.account_id = Some("bad\naccount".to_owned());
        } else {
            config.api_key = "bad\ntoken".to_owned();
        }
        let error = build_request(&config, "thread-id").expect_err("invalid mutable header");
        assert!(matches!(error, LlmError::ReloadableConfig(_)));
        assert_eq!(
            error.retry_decision().map(|decision| decision.class),
            Some(tau_provider::retry_policy::RetryClass::Auth)
        );

        config.api_key = "repaired-token".to_owned();
        config.account_id = Some("repaired-account".to_owned());
        build_request(&config, "thread-id").expect("repaired profile request");
    }
}

/// Unsupported configured schemes remain retryable because profile reload can
/// repair the endpoint before a later attempt.
#[test]
fn unsupported_ws_scheme_is_reloadable() {
    let mut config = test_responses_config();
    config.base_url = "file:///tmp/provider".to_owned();
    let error = build_request(&config, "thread-id").expect_err("unsupported WS scheme");
    assert!(matches!(error, LlmError::ReloadableConfig(_)));
    assert_eq!(
        error.retry_decision().map(|decision| decision.class),
        Some(tau_provider::retry_policy::RetryClass::Auth)
    );
    config.base_url = "https://chatgpt.com/backend-api".to_owned();
    build_request(&config, "thread-id").expect("repaired WS URL");
}

/// A fresh WebSocket upgrade that never resolves must return a retryable,
/// content-free transport timeout instead of holding the prompt forever.
#[test]
fn ws_connect_wait_is_bounded() {
    let mut abort = NeverAbort;
    let result = wait_for_connect(
        &ws_runtime::handle(),
        &mut abort,
        Duration::from_millis(20),
        std::future::pending::<Result<(), ()>>(),
    );
    assert!(matches!(result, Err(ConnectWaitError::Timeout)));
    let network = crate::test_network_policy();
    let error = map_connect_wait_error(
        ConnectWaitError::Timeout,
        &network,
        "wss://target.example/codex/responses",
    );
    let LlmError::Outbound(outbound) = error.root_error() else {
        panic!("expected typed deadline");
    };
    assert!(matches!(
        error.evidence(),
        Some(crate::attempt_failure::AttemptFailureEvidence::Transport {
            phase: crate::attempt_failure::TransportPhase::PreUpgrade,
            established: false,
            kind: crate::attempt_failure::TransportFailureKind::Outbound,
            ..
        })
    ));
    assert_eq!(outbound.route(), tau_provider::OutboundRouteKind::Direct);
    assert_eq!(outbound.phase(), tau_provider::OutboundPhase::Connect);
    assert_eq!(outbound.kind(), tau_provider::OutboundErrorKind::Deadline);
    assert_eq!(
        error.retry_decision().map(|decision| decision.class),
        Some(tau_provider::retry_policy::RetryClass::Transport)
    );
}

/// Coalesced registration wakes must preserve a pending upgrade. After the
/// first hint is consumed, a subsequent confirmed wake must still cancel it.
#[test]
fn ws_connect_rechecks_hints_without_restarting_the_upgrade() {
    for (cancel, ready) in [(false, true), (true, false), (true, true)] {
        let aborted = AtomicBool::new(false);
        let wake = OnceCell::new();
        let mut abort = HintingAbort {
            aborted: &aborted,
            wake: &wake,
        };
        let mut pending = true;
        let connect = std::future::poll_fn(|_| {
            if std::mem::take(&mut pending) {
                return Poll::Pending;
            }
            if cancel {
                aborted.store(true, Ordering::SeqCst);
                wake.get().expect("registered")();
            }
            if ready {
                Poll::Ready(Ok::<_, ()>(()))
            } else {
                Poll::Pending
            }
        });
        let result = wait_for_connect(
            &ws_runtime::handle(),
            &mut abort,
            Duration::from_secs(1),
            connect,
        );
        if cancel {
            assert!(aborted.load(Ordering::SeqCst));
            assert!(matches!(result, Err(ConnectWaitError::Canceled)));
        } else {
            assert!(matches!(result, Ok(())));
        }
    }
}

/// A stream of stale hints cannot renew the connection deadline.
#[test]
fn ws_connect_repeated_hints_do_not_extend_timeout() {
    let aborted = AtomicBool::new(false);
    let wake = OnceCell::new();
    let mut abort = HintingAbort {
        aborted: &aborted,
        wake: &wake,
    };
    let started = Instant::now();
    let connect = std::future::poll_fn(|_| {
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "deadline starved"
        );
        wake.get().expect("registered")();
        Poll::Pending::<Result<(), ()>>
    });
    let result = wait_for_connect(
        &ws_runtime::handle(),
        &mut abort,
        Duration::from_millis(20),
        connect,
    );
    assert!(matches!(result, Err(ConnectWaitError::Timeout)));
}

struct HintingAbort<'a> {
    aborted: &'a AtomicBool,
    wake: &'a OnceCell<Arc<dyn Fn() + Send + Sync>>,
}

impl TurnAbort for HintingAbort<'_> {
    fn is_aborted(&mut self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    fn register_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) -> Box<dyn TurnAbortWaker> {
        self.wake.get_or_init(|| waker.clone());
        waker();
        waker();
        Box::new(TestAbortWaker)
    }
}

/// Cancellation must wake a fresh WebSocket upgrade before its connection
/// deadline, matching the cooperative wake contract used by active turns.
#[test]
fn ws_connect_wait_is_cancellation_aware() {
    let aborted = Arc::new(AtomicBool::new(false));
    let (registered_tx, registered_rx) = std_mpsc::channel();
    let waker = Arc::new(Mutex::new(None));
    let mut abort = CapturingAbort {
        aborted: Arc::clone(&aborted),
        registered_tx,
        waker: Arc::clone(&waker),
    };
    let (result_tx, result_rx) = std_mpsc::channel();

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let result = wait_for_connect(
                &ws_runtime::handle(),
                &mut abort,
                Duration::from_secs(30),
                std::future::pending::<Result<(), ()>>(),
            );
            result_tx.send(result).expect("result receiver");
        });
        registered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("connect abort waker registration");

        aborted.store(true, Ordering::SeqCst);
        waker
            .lock()
            .expect("waker slot lock")
            .as_ref()
            .expect("registered connect waker")
            .clone()();
        assert!(matches!(
            result_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("connect cancellation result"),
            Err(ConnectWaitError::Canceled)
        ));
    });
}

/// An abort source may become canceled while registering without invoking a
/// late waker; the mandatory post-registration check must still win
/// immediately.
#[test]
fn ws_connect_rechecks_cancellation_after_waker_registration() {
    struct AbortDuringRegistration(bool);
    impl TurnAbort for AbortDuringRegistration {
        fn is_aborted(&mut self) -> bool {
            self.0
        }

        fn register_waker(
            &mut self,
            _waker: Arc<dyn Fn() + Send + Sync + 'static>,
        ) -> Box<dyn TurnAbortWaker> {
            self.0 = true;
            Box::new(TestAbortWaker)
        }
    }

    let mut abort = AbortDuringRegistration(false);
    let result = wait_for_connect(
        &ws_runtime::handle(),
        &mut abort,
        Duration::from_secs(30),
        std::future::pending::<Result<(), ()>>(),
    );
    assert!(matches!(result, Err(ConnectWaitError::Canceled)));
    assert!(matches!(
        map_connect_wait_error(
            ConnectWaitError::Canceled,
            &crate::test_network_policy(),
            "wss://target.example/codex/responses",
        ),
        LlmError::Canceled
    ));
}

struct PromptFixture {
    context: tau_proto::PromptContext,
    session_id: tau_proto::SessionId,
    agent_id: tau_proto::AgentId,
    originator: tau_proto::PromptOriginator,
}

impl PromptFixture {
    fn new() -> Self {
        Self {
            context: tau_proto::PromptContext::default(),
            session_id: tau_proto::SessionId::parse("session-test")
                .expect("known-safe SessionId must be valid"),
            agent_id: tau_proto::AgentId::parse("agent-test").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }
    }

    fn payload(&self) -> PromptPayload<'_> {
        PromptPayload {
            system_prompt: "",
            context: &self.context,
            hosted_tools: &[],
            tools: &[],
            params: tau_proto::ModelParams::default(),
            tool_choice: tau_proto::ToolChoice::default(),
            compaction: None,
            originator: &self.originator,
            session_id: &self.session_id,
            agent_id: &self.agent_id,
            debug_provider_requests: false,
        }
    }
}

/// A localhost WebSocket round trip must use the production upgrade, request
/// lowering, reader task, frame parser, and typed stream-state accumulation.
#[test]
fn localhost_ws_round_trip_lowers_and_parses_production_frames() {
    let frames = [
        serde_json::json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "delta": "hello",
        }),
        serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {
                "type": "function_call",
                "id": "fc_local",
                "call_id": "call_local",
                "name": "shell",
                "status": "in_progress",
            },
        }),
        serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 1,
            "delta": "{\"command\":\"pwd\"}",
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_local",
                "usage": {
                    "input_tokens": 11,
                    "output_tokens": 7,
                    "input_tokens_details": { "cached_tokens": 3 },
                },
            },
        }),
    ]
    .map(|frame| frame.to_string())
    .to_vec();
    let server = TestWsServer::spawn(ServerScript::Frames(frames));
    let mut config = test_responses_config();
    config.base_url = server.base_url();
    config.account_id = Some("account-local".to_owned());
    let fixture = PromptFixture::new();
    let request = fixture.payload();
    let mut abort = NeverAbort;
    let mut conn = WsConn::connect(
        &config,
        "thread-local",
        &crate::test_network_policy(),
        &mut abort,
    )
    .expect("connect localhost WebSocket");

    let result = conn
        .run_turn(
            &config,
            "ap-local-round-trip",
            &request,
            None,
            &mut abort,
            &mut |_| {},
            &mut |_| {},
        )
        .expect("complete localhost WebSocket turn");
    server.wait_for_request();
    let capture = server.capture();
    let capture = capture.lock().expect("localhost WebSocket capture");
    assert_eq!(capture.requests.len(), 1);
    let envelope: serde_json::Value =
        serde_json::from_str(&capture.requests[0]).expect("production request envelope");
    assert_eq!(envelope["type"], "response.create");
    assert_eq!(envelope["model"], "gpt-test");
    assert_eq!(
        capture.headers.get("thread-id").map(String::as_str),
        Some("thread-local")
    );
    assert_eq!(
        capture.headers.get("session-id").map(String::as_str),
        Some("thread-local")
    );
    assert_eq!(
        capture
            .headers
            .get("chatgpt-account-id")
            .map(String::as_str),
        Some("account-local")
    );
    drop(capture);

    assert_eq!(result.aggregate_assistant_text(), "hello");
    assert_eq!(result.response_id.as_deref(), Some("resp_local"));
    assert_eq!(result.input_tokens, Some(11));
    assert_eq!(result.cached_tokens, Some(3));
    assert_eq!(result.output_tokens, Some(7));
    let output = result.into_output_items();
    assert_eq!(output.len(), 2);
    let tau_proto::ContextItem::ToolCall(call) = &output[1] else {
        panic!("expected parsed function call");
    };
    assert_eq!(call.call_id.as_str(), "call_local");
    assert_eq!(call.name.as_str(), "shell");
    assert_eq!(
        call.raw_arguments_json.as_deref(),
        Some("{\"command\":\"pwd\"}")
    );

    drop(conn);
    server.join();
}

/// A silent upgraded localhost peer must be interrupted through the production
/// connection's abort-waker path and return typed cancellation.
#[test]
fn localhost_ws_silent_turn_returns_typed_cancellation() {
    let server = TestWsServer::spawn(ServerScript::Silent);
    let mut config = test_responses_config();
    config.base_url = server.base_url();
    let fixture = PromptFixture::new();
    let request = fixture.payload();
    let mut connect_abort = NeverAbort;
    let mut conn = WsConn::connect(
        &config,
        "thread-cancel",
        &crate::test_network_policy(),
        &mut connect_abort,
    )
    .expect("connect localhost WS");
    let aborted = Arc::new(AtomicBool::new(false));
    let (registered_tx, registered_rx) = std_mpsc::channel();
    let waker = Arc::new(Mutex::new(None));
    let mut abort = CapturingAbort {
        aborted: Arc::clone(&aborted),
        registered_tx,
        waker: Arc::clone(&waker),
    };
    let (result_tx, result_rx) = std_mpsc::channel();

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let result = conn.run_turn(
                &config,
                "ap-local-cancel",
                &request,
                None,
                &mut abort,
                &mut |_| {},
                &mut |_| {},
            );
            result_tx
                .send(result)
                .expect("cancellation result receiver");
        });
        server.wait_for_request();
        registered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("turn abort-waker registration");
        aborted.store(true, Ordering::SeqCst);
        waker
            .lock()
            .expect("waker slot lock")
            .as_ref()
            .expect("registered turn waker")();
        assert!(matches!(
            result_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("typed cancellation result"),
            Err(LlmError::Canceled)
        ));
    });

    drop(conn);
    server.join();
}

/// A silent upgraded localhost peer must traverse the production reader and
/// request writer before the test-sized provider-frame idle deadline fires.
#[test]
fn localhost_ws_silent_turn_returns_typed_idle_timeout() {
    let server = TestWsServer::spawn(ServerScript::Silent);
    let mut config = test_responses_config();
    config.base_url = server.base_url();
    let fixture = PromptFixture::new();
    let request = fixture.payload();
    let envelope = build_ws_envelope(&config, &request, None, None);
    let mut abort = NeverAbort;
    let mut conn = WsConn::connect(
        &config,
        "thread-timeout",
        &crate::test_network_policy(),
        &mut abort,
    )
    .expect("connect localhost WS");

    let result = conn.run_envelope_with_timeouts(
        "ap-local-timeout",
        &envelope,
        EnvelopeExecution {
            request_identity: None,
            on_transport_dispatch: None,
            after_transport_dispatch: None,
            response_capture: None,
            evidence_mode: path_crate_attempt_failure::ProviderEvidenceMode::LiveOnly,
            timeouts: EnvelopeTimeouts {
                idle: Duration::from_millis(20),
                absolute: None,
            },
            response_mode: ResponseMode::Ordinary,
        },
        &mut abort,
        &mut |_| {},
        &mut |_| {},
        &mut None,
    );
    server.wait_for_request();
    let body = http_status_zero(result);
    assert!(body.contains("provider stream idle timeout"), "{body}");
    assert!(body.contains("transport=Websocket"), "{body}");
    assert!(body.contains("agent_prompt_id=ap-local-timeout"), "{body}");
    assert!(body.contains("partial_output=false"), "{body}");
    let error = LlmError::HttpStatus(0, body);
    assert_eq!(
        error.retry_decision().map(|decision| decision.class),
        Some(tau_provider::retry_policy::RetryClass::Transport)
    );

    drop(conn);
    server.join();
}

/// The production reader observes protocol liveness without admitting it to
/// the application queue or postponing application silence failure. The
/// terminal summary survives that error and never logs heartbeat payloads.
#[test]
fn localhost_ws_controls_do_not_postpone_application_timeout() {
    let server = TestWsServer::spawn(ServerScript::ControlsOnly);
    let mut config = test_responses_config();
    config.base_url = server.base_url();
    let fixture = PromptFixture::new();
    let envelope = build_ws_envelope(&config, &fixture.payload(), None, None);
    let mut abort = NeverAbort;
    let mut conn = WsConn::connect(
        &config,
        "thread-controls",
        &crate::test_network_policy(),
        &mut abort,
    )
    .expect("localhost connect");
    let output = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();
    let started = Instant::now();
    let result = tracing::subscriber::with_default(subscriber, || {
        conn.run_envelope_with_timeouts(
            "ap-controls",
            &envelope,
            EnvelopeExecution {
                request_identity: None,
                on_transport_dispatch: None,
                after_transport_dispatch: None,
                response_capture: None,
                evidence_mode: path_crate_attempt_failure::ProviderEvidenceMode::LiveOnly,
                timeouts: EnvelopeTimeouts {
                    idle: Duration::from_millis(100),
                    absolute: None,
                },
                response_mode: ResponseMode::Ordinary,
            },
            &mut abort,
            &mut |_| {},
            &mut |_| {},
            &mut None,
        )
    });
    let body = http_status_zero(result);
    assert!(body.contains("provider stream idle timeout"), "{body}");
    assert!(body.contains("partial_output=false"), "{body}");
    assert!(started.elapsed() < Duration::from_secs(1));
    let log = String::from_utf8(output.0.lock().expect("trace lock").clone()).expect("UTF-8");
    assert!(log.contains("outcome=\"response_idle_timeout\""), "{log}");
    assert!(log.contains("application_idle_timeout_ms=100"), "{log}");
    assert!(log.contains("frame_count=0"), "{log}");
    assert!(!log.contains("received_ping_count=0"), "{log}");
    assert!(!log.contains("received_pong_count=0"), "{log}");
    assert!(log.contains("last_received_ping_ago_ms="), "{log}");
    assert!(log.contains("last_received_pong_ago_ms="), "{log}");
    assert!(!log.contains("private-ping-payload"), "{log}");
    assert!(!log.contains("private-pong-payload"), "{log}");
    drop(conn);
    server.join();
}

/// Deadline selection preserves five minutes by default, allows a fifteen
/// minute application quiet interval, and leaves both compaction modes alone.
#[test]
fn ordinary_inference_selects_configured_idle_deadline_only() {
    let mut config = test_responses_config();
    assert_eq!(
        inference_idle_timeout(&config, ResponseMode::Ordinary),
        Duration::from_secs(300)
    );
    config.application_idle_timeout = Duration::from_secs(900);
    let longer = inference_idle_timeout(&config, ResponseMode::Ordinary);
    assert_eq!(
        longer.saturating_sub(Duration::from_secs(300)),
        Duration::from_secs(600)
    );
    assert_eq!(
        longer.saturating_sub(Duration::from_secs(900)),
        Duration::ZERO
    );
    assert_eq!(
        inference_idle_timeout(&config, ResponseMode::Compact),
        Duration::from_secs(300)
    );
    assert_eq!(
        inference_idle_timeout(&config, ResponseMode::LocalSummary),
        Duration::from_secs(300)
    );
}

/// Ensure WebSocket turns wake promptly from registered cancellation rather
/// than waiting for the five-minute provider-stream idle timeout.
#[test]
fn ws_turn_abort_waker_returns_typed_cancellation_promptly() {
    let (mut conn, _inbound_tx, _outbound_rx) = test_ws_conn();
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let request = fixture.payload();
    let aborted = Arc::new(AtomicBool::new(false));
    let (registered_tx, registered_rx) = std_mpsc::channel();
    let waker = Arc::new(Mutex::new(None));
    let mut abort = CapturingAbort {
        aborted: Arc::clone(&aborted),
        registered_tx,
        waker: Arc::clone(&waker),
    };
    let (result_tx, result_rx) = std_mpsc::channel();

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let result = conn.run_turn(
                &config,
                "ap-ws-abort",
                &request,
                None,
                &mut abort,
                &mut |_| {},
                &mut |_| {},
            );
            result_tx.send(result).expect("result receiver");
        });
        registered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("abort waker registration");

        let start = Instant::now();
        aborted.store(true, Ordering::SeqCst);
        let wake = waker
            .lock()
            .expect("waker slot lock")
            .as_ref()
            .expect("registered waker")
            .clone();
        wake();

        let result = result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("prompt cancellation result");
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(matches!(result, Err(LlmError::Canceled)));
    });
}

/// Regression for tau-agent-jx2z: a WebSocket turn that never receives a
/// terminal provider frame must trip the per-turn idle watchdog instead of
/// waiting forever on a quiet pooled socket.
#[test]
fn ws_turn_returns_idle_timeout_error_after_stalled_frame_stream() {
    let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let request = fixture.payload();
    let envelope = build_ws_envelope(&config, &request, None, None);
    let mut abort = NeverAbort;

    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.output_text.delta","delta":"hello"}"#.into(),
        })
        .expect("queue partial WS frame");
    let result = conn.run_envelope_with_timeouts(
        "ap-stalled-ws",
        &envelope,
        EnvelopeExecution {
            request_identity: None,
            on_transport_dispatch: None,
            after_transport_dispatch: None,
            response_capture: None,
            evidence_mode: path_crate_attempt_failure::ProviderEvidenceMode::LiveOnly,
            timeouts: EnvelopeTimeouts {
                idle: Duration::from_millis(50),
                absolute: None,
            },
            response_mode: ResponseMode::Ordinary,
        },
        &mut abort,
        &mut |_| {},
        &mut |_| {},
        &mut None,
    );

    let body = http_status_zero(result);
    assert!(body.contains("provider stream idle timeout"), "{body}");
    assert!(body.contains("transport=Websocket"), "{body}");
    assert!(body.contains("agent_prompt_id=ap-stalled-ws"), "{body}");
    assert!(body.contains("elapsed="), "{body}");
    assert!(body.contains("idle="), "{body}");
    assert!(body.contains("idle_timeout="), "{body}");
    assert!(body.contains("partial_output=true"), "{body}");
}

/// Recognized lifecycle metadata refreshes frame liveness but never counts as
/// semantic progress; silence afterward still returns the typed idle timeout
/// consumed by the logical retry policy.
#[test]
fn ws_metadata_only_frames_then_silence_returns_nonsemantic_idle_timeout() {
    let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let envelope = build_ws_envelope(&config, &fixture.payload(), None, None);
    let mut abort = NeverAbort;
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.created","response":{"id":"resp-metadata"}}"#.into(),
        })
        .expect("queue initial lifecycle metadata");
    let delayed_metadata = inbound_tx.clone();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        delayed_metadata
            .send_blocking(InboundEvent::Event {
                read: None,
                text: r#"{"type":"response.in_progress","response":{"id":"resp-metadata"}}"#.into(),
            })
            .expect("queue delayed lifecycle metadata");
    });

    let started = Instant::now();
    let result = conn.run_envelope_with_timeouts(
        "ap-metadata-silence",
        &envelope,
        EnvelopeExecution {
            request_identity: None,
            on_transport_dispatch: None,
            after_transport_dispatch: None,
            response_capture: None,
            evidence_mode: path_crate_attempt_failure::ProviderEvidenceMode::LiveOnly,
            timeouts: EnvelopeTimeouts {
                idle: Duration::from_secs(1),
                absolute: None,
            },
            response_mode: ResponseMode::Ordinary,
        },
        &mut abort,
        &mut |_| {},
        &mut |_| {},
        &mut None,
    );
    sender.join().expect("metadata sender");

    let error = match result {
        Ok(_) => panic!("metadata-only response must time out"),
        Err(error) => error,
    };
    let body = match error.root_error() {
        LlmError::HttpStatus(0, body) => body,
        other => panic!("typed idle timeout, got {other:?}"),
    };
    assert!(body.contains("provider stream idle timeout"), "{body}");
    assert!(body.contains("partial_output=false"), "{body}");
    assert!(
        started.elapsed() >= Duration::from_millis(1_050),
        "the delayed metadata frame must refresh raw-frame liveness"
    );
    assert_eq!(
        error.retry_decision().map(|decision| decision.class),
        Some(tau_provider::retry_policy::RetryClass::Transport)
    );
}

/// Aggregate diagnostics consume the owning parser's accepted disposition for
/// lifecycle, semantic, and ignored future events instead of maintaining a
/// second event-language table.
#[test]
fn websocket_event_diagnostics_use_parser_owned_dispositions() {
    for (event, expected) in [
        (
            serde_json::json!({"type":"response.created"}),
            ParsedEventDisposition::Recognized,
        ),
        (
            serde_json::json!({"type":"response.compaction.compacting","output_index":0,"item_id":"cmp_1"}),
            ParsedEventDisposition::Recognized,
        ),
        (
            serde_json::json!({
                "type":"response.output_text.delta",
                "output_index":0,
                "delta":"x"
            }),
            ParsedEventDisposition::Semantic,
        ),
        (
            serde_json::json!({"type":"response.future_metadata"}),
            ParsedEventDisposition::Unknown,
        ),
    ] {
        let mut state = StreamState::new();
        let application = apply_ws_json_event_observed_with_limit(
            &mut state,
            &event,
            None,
            MAX_RETAINED_STATE_BYTES,
            &mut |_| {},
        )
        .expect("synthetic event accepted");
        assert_eq!(application.disposition, expected);
        assert!(!application.terminal);
    }
}

/// Prewarm's elapsed absolute deadline wins even when nonterminal provider
/// frames are already queued for processing.
#[test]
fn prewarm_absolute_timeout_preempts_queued_nonterminal_frames() {
    let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let request = fixture.payload();
    let envelope = build_ws_envelope(&config, &request, None, Some(false));
    let mut abort = NeverAbort;
    for _ in 0..4 {
        inbound_tx
            .send_blocking(InboundEvent::Event {
                read: None,
                text: r#"{"type":"response.output_text.delta","delta":"x"}"#.into(),
            })
            .expect("queue nonterminal frame");
    }

    let result = conn.run_envelope_with_timeouts(
        "<prewarm>",
        &envelope,
        EnvelopeExecution {
            request_identity: None,
            on_transport_dispatch: None,
            after_transport_dispatch: None,
            response_capture: None,
            evidence_mode: path_crate_attempt_failure::ProviderEvidenceMode::LiveOnly,
            timeouts: EnvelopeTimeouts {
                idle: Duration::from_secs(1),
                absolute: Some(Duration::ZERO),
            },
            response_mode: ResponseMode::Ordinary,
        },
        &mut abort,
        &mut |_| {},
        &mut |_| {},
        &mut None,
    );

    assert!(matches!(
        result,
        Err(LlmError::HttpStatus(0, body))
            if body == "websocket prewarm response timeout"
    ));
}

/// Rejected provider data frames still contribute to cumulative transport bytes
/// before the socket is retired.
#[test]
fn malformed_text_frame_counts_bytes_before_protocol_error() {
    let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let request = fixture.payload();
    let malformed = "{not-json";
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: malformed.into(),
        })
        .expect("queue malformed frame");
    let mut observed_bytes = 0;
    let error = match conn.run_turn(
        &config,
        "ap-malformed",
        &request,
        None,
        &mut NeverAbort,
        &mut |_| {},
        &mut |state| observed_bytes = state.response_bytes_received(),
    ) {
        Ok(_) => panic!("malformed frame must retire socket"),
        Err(error) => error,
    };
    assert!(matches!(error.root_error(), LlmError::HttpStatus(0, _)));
    assert_eq!(observed_bytes, malformed.len() as u64);
}

/// Tau must own the exact one-MiB limits instead of inheriting tungstenite's
/// larger dependency defaults.
#[test]
fn websocket_config_caps_frames_and_complete_messages_at_one_mibibyte() {
    let config = websocket_config();
    assert_eq!(config.max_frame_size, Some(1024 * 1024));
    assert_eq!(config.max_message_size, Some(1024 * 1024));
}

/// A complete one-MiB text message assembled from smaller wire fragments is
/// accepted by the production transport, while its first excess byte is
/// terminal.
#[test]
fn production_fragmented_message_accepts_equality_and_retires_on_excess() {
    let completion = r#"{"type":"response.completed","response":{"id":"fragmented"}}"#;
    let exact = padded_json(completion, MAX_WS_EVENT_BYTES);
    let midpoint = MAX_WS_EVENT_BYTES / 2;
    let (result, _, _) = run_local_resource_script(ServerScript::FragmentedText {
        first: exact[..midpoint].to_owned(),
        second: exact[midpoint..].to_owned(),
    });
    result.expect("exact complete-message limit");

    let excess = padded_json(completion, MAX_WS_EVENT_BYTES + 1);
    let (result, reader_retired, writer_retired) =
        run_local_resource_script(ServerScript::FragmentedText {
            first: excess[..midpoint].to_owned(),
            second: excess[midpoint..].to_owned(),
        });
    assert!(matches!(result, Err(LlmError::ResponseResourceLimit)));
    assert!(reader_retired && writer_retired);
}

/// One unfragmented frame exercises the independent production frame cap at
/// exact equality and at the first excess byte.
#[test]
fn production_frame_accepts_equality_and_retires_on_excess() {
    let completion = r#"{"type":"response.completed","response":{"id":"frame"}}"#;
    run_local_resource_script(ServerScript::Frames(vec![padded_json(
        completion,
        MAX_WS_EVENT_BYTES,
    )]))
    .0
    .expect("exact frame limit");
    let (result, reader_retired, writer_retired) = run_local_resource_script(ServerScript::Frames(
        vec![padded_json(completion, MAX_WS_EVENT_BYTES + 1)],
    ));
    assert!(matches!(result, Err(LlmError::ResponseResourceLimit)));
    assert!(reader_retired && writer_retired);
}

/// The production reader accepts exactly 64 MiB across a finite attempt and
/// rejects byte 64 MiB + 1 before parsing, even under a queued frame flood.
#[test]
fn production_attempt_budget_accepts_equality_and_rejects_first_excess() {
    let terminal = padded_json(
        r#"{"type":"response.completed","response":{"id":"exact-attempt"}}"#,
        MAX_WS_EVENT_BYTES,
    );
    let mut expected = String::new();
    let mut exact = Vec::new();
    for sequence in 0..63 {
        let delta = format!("{sequence:02},");
        expected.push_str(&delta);
        exact.push(padded_json(
            &serde_json::json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "delta": delta,
            })
            .to_string(),
            MAX_WS_EVENT_BYTES,
        ));
    }
    exact.push(terminal);
    let state = run_local_resource_script(ServerScript::Frames(exact))
        .0
        .expect("exact cumulative attempt limit");
    assert_eq!(
        state.aggregate_assistant_text(),
        expected,
        "flood must not drop or reorder data"
    );

    let mut excess = vec![padded_json("{}", MAX_WS_EVENT_BYTES); 64];
    excess.push("{}".to_owned());
    let (result, reader_retired, writer_retired) =
        run_local_resource_script(ServerScript::Frames(excess));
    assert!(matches!(result, Err(LlmError::ResponseResourceLimit)));
    assert!(reader_retired && writer_retired);
}

/// Equality at the cumulative attempt limit is accepted, including carried
/// repair bytes, while the first byte beyond it is rejected.
#[test]
fn cumulative_attempt_bytes_accept_exact_limit_and_reject_first_excess() {
    assert_eq!(
        checked_attempt_response_bytes(MAX_ATTEMPT_RESPONSE_BYTES - 1, 1),
        Some(MAX_ATTEMPT_RESPONSE_BYTES)
    );
    assert_eq!(
        checked_attempt_response_bytes(MAX_ATTEMPT_RESPONSE_BYTES, 1),
        None
    );
    assert_eq!(
        checked_attempt_response_bytes(MAX_ATTEMPT_RESPONSE_BYTES - 17, 17),
        Some(MAX_ATTEMPT_RESPONSE_BYTES)
    );
}

/// Bytes carried from a discarded transparent repair dispatch participate in
/// the live turn-owner check at exact equality and first excess.
#[test]
fn carried_repair_bytes_share_the_production_attempt_budget() {
    let completion = r#"{"type":"response.completed","response":{"id":"repair-budget"}}"#;
    for excess in [false, true] {
        let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
        let carried = MAX_ATTEMPT_RESPONSE_BYTES - completion.len() as u64 + u64::from(excess);
        conn.carry_response_bytes(carried);
        inbound_tx
            .send_blocking(InboundEvent::Event {
                read: None,
                text: completion.into(),
            })
            .expect("queue completion");
        let config = test_responses_config();
        let fixture = PromptFixture::new();
        let result = conn.run_turn(
            &config,
            "ap-repair-budget",
            &fixture.payload(),
            None,
            &mut NeverAbort,
            &mut |_| {},
            &mut |_| {},
        );
        if excess {
            assert!(matches!(result, Err(LlmError::ResponseResourceLimit)));
        } else {
            assert_eq!(
                result
                    .expect("exact carried-repair equality")
                    .transport_response_bytes(),
                MAX_ATTEMPT_RESPONSE_BYTES
            );
        }
    }
}

/// Retained-state admission is transactional: equality commits the event, but
/// the first excess returns the fixed error without mutating semantic state.
#[test]
fn retained_state_budget_accepts_equality_and_rejects_before_mutation() {
    let event = serde_json::json!({
        "type": "response.output_text.delta",
        "output_index": 0,
        "delta": "bounded text"
    });
    let mut admitted = StreamState::new();
    apply_parsed_json_event(&mut admitted, &event, None, &mut |_| {})
        .expect("measure admitted state");
    let exact = admitted.logical_retained_bytes();

    let mut equality = StreamState::new();
    apply_ws_json_event_with_limit(&mut equality, &event, None, exact, &mut |_| {})
        .expect("equality is accepted");
    assert_eq!(equality.logical_retained_bytes(), exact);

    let mut excess = StreamState::new();
    let mut updates = 0;
    let error =
        apply_ws_json_event_with_limit(&mut excess, &event, None, exact - 1, &mut |_| updates += 1)
            .expect_err("first excess is terminal");
    assert!(matches!(error, LlmError::ResponseResourceLimit));
    assert_eq!(
        crate::CodexError(LlmError::ResponseResourceLimit).to_string(),
        "Codex WebSocket response resource limit exceeded"
    );
    assert_eq!(
        crate::CodexError(LlmError::InvalidResponse("private provider data".into())).to_string(),
        "provider returned an invalid response"
    );
    assert!(
        error.retry_decision().is_none(),
        "resource excess must not enter logical retry"
    );
    assert_eq!(
        super::super::pool::recovery_decision(&error, false),
        super::super::pool::RecoveryDecision::Surface,
        "resource excess must not spend transparent repair"
    );
    assert_eq!(excess.logical_retained_bytes(), 0);
    assert_eq!(updates, 0);
}

/// Citation admission charges canonical URL and UTF-8 title bytes independently
/// of the raw message sidecar, accepts exact equality, and rejects first
/// excess.
#[test]
fn citation_retained_bytes_are_admitted_before_message_mutation() {
    let text = "é";
    let title = "Café";
    let item = serde_json::json!({
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "output_text",
            "text": text,
            "annotations": [{
                "type": "url_citation",
                "start_index": 0,
                "end_index": 1,
                "url": "https://example.com/é",
                "title": title
            }]
        }]
    });
    let raw = item.to_string();
    let event = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": item
    });
    let canonical_url = "https://example.com/%C3%A9";
    let citation_bytes = (canonical_url.len() + title.len()) as u64;
    let expected = std::mem::size_of::<OutputItemAccumulator>() as u64
        + (text.len() as u64 * 2)
        + raw.len() as u64
        + citation_bytes;

    assert_eq!(
        projected_retained_state_bytes(&StreamState::new(), &event, Some(&raw))
            .expect("project cited message"),
        expected
    );

    let mut exact = StreamState::new();
    apply_ws_json_event_with_limit(&mut exact, &event, Some(&raw), expected, &mut |_| {})
        .expect("exact citation-retained limit");
    assert_eq!(exact.admitted_retained_state_bytes(), expected);
    assert_eq!(exact.logical_retained_bytes(), expected);
    assert!(matches!(
        &exact.output_items[0],
        OutputItemAccumulator::Message(message)
            if matches!(
                message.citations.as_slice(),
                [tau_proto::ContentPart::UrlCitation { citation }]
                    if citation.url() == canonical_url && citation.title() == title
            )
    ));

    let mut excess = StreamState::new();
    let mut updates = 0;
    assert!(matches!(
        apply_ws_json_event_with_limit(&mut excess, &event, Some(&raw), expected - 1, &mut |_| {
            updates += 1
        }),
        Err(LlmError::ResponseResourceLimit)
    ));
    assert!(excess.output_items.is_empty());
    assert_eq!(excess.admitted_retained_state_bytes(), 0);
    assert_eq!(updates, 0);
}

/// Message replacement recomputes validated citation bytes, while incremental
/// item and text updates preserve them until another output family takes the
/// slot.
#[test]
fn citation_retained_bytes_follow_message_transitions() {
    let cited_item = serde_json::json!({
        "type": "message",
        "role": "assistant",
        "phase": "commentary",
        "content": [{
            "type": "output_text",
            "text": "a",
            "annotations": [{
                "type": "url_citation",
                "start_index": 0,
                "end_index": 1,
                "url": "https://example.com/first",
                "title": "初"
            }]
        }]
    });
    let cited_raw = cited_item.to_string();
    let cited_event = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": cited_item
    });
    let mut state = StreamState::new();
    apply_ws_json_event_with_limit(
        &mut state,
        &cited_event,
        Some(&cited_raw),
        u64::MAX,
        &mut |_| {},
    )
    .expect("insert cited message");
    let cited_bytes = ("https://example.com/first".len() + "初".len()) as u64;
    assert_eq!(
        state.logical_retained_bytes(),
        std::mem::size_of::<OutputItemAccumulator>() as u64
            + 2
            + cited_raw.len() as u64
            + cited_bytes
    );

    let added = serde_json::json!({
        "type": "response.output_item.added",
        "output_index": 0,
        "item": {"type": "message", "role": "assistant", "phase": "final_answer"}
    });
    let before_added = state.admitted_retained_state_bytes();
    assert_eq!(
        projected_retained_state_bytes(&state, &added, None).expect("project non-done message"),
        before_added
    );
    apply_ws_json_event_with_limit(&mut state, &added, None, u64::MAX, &mut |_| {})
        .expect("preserve citations through non-done message");
    assert_eq!(state.logical_retained_bytes(), before_added);

    for event in [
        serde_json::json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "delta": "!"
        }),
        serde_json::json!({
            "type": "response.output_text.done",
            "output_index": 0,
            "text": "ok"
        }),
    ] {
        let projected =
            projected_retained_state_bytes(&state, &event, None).expect("project text update");
        apply_ws_json_event_with_limit(&mut state, &event, None, u64::MAX, &mut |_| {})
            .expect("preserve citations through text update");
        assert_eq!(state.admitted_retained_state_bytes(), projected);
        assert_eq!(state.logical_retained_bytes(), projected);
        assert!(matches!(
            &state.output_items[0],
            OutputItemAccumulator::Message(message)
                if matches!(
                    message.citations.as_slice(),
                    [tau_proto::ContentPart::UrlCitation { .. }]
                )
        ));
    }

    for (url, title) in [
        (Some("https://example.com/replacement"), Some("new")),
        (Some("javascript:unsafe"), Some("invalid")),
        (None, None),
    ] {
        let annotations = match (url, title) {
            (Some(url), Some(title)) => serde_json::json!([{
                "type": "url_citation",
                "start_index": 0,
                "end_index": 1,
                "url": url,
                "title": title
            }]),
            _ => serde_json::json!([]),
        };
        let item = serde_json::json!({
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": "z",
                "annotations": annotations
            }]
        });
        let raw = item.to_string();
        let event = serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": item
        });
        let expected_citation_bytes = match url {
            Some("https://example.com/replacement") => {
                ("https://example.com/replacement".len() + "new".len()) as u64
            }
            _ => 0,
        };
        let expected = std::mem::size_of::<OutputItemAccumulator>() as u64
            + 2
            + raw.len() as u64
            + expected_citation_bytes;
        assert_eq!(
            projected_retained_state_bytes(&state, &event, Some(&raw))
                .expect("project replacement message"),
            expected
        );
        apply_ws_json_event_with_limit(&mut state, &event, Some(&raw), u64::MAX, &mut |_| {})
            .expect("replace message citations");
        assert_eq!(state.admitted_retained_state_bytes(), expected);
        assert_eq!(state.logical_retained_bytes(), expected);
    }

    apply_ws_json_event_with_limit(
        &mut state,
        &cited_event,
        Some(&cited_raw),
        u64::MAX,
        &mut |_| {},
    )
    .expect("restore cited message before item-family replacement");
    assert!(matches!(
        &state.output_items[0],
        OutputItemAccumulator::Message(message)
            if matches!(
                message.citations.as_slice(),
                [tau_proto::ContentPart::UrlCitation { .. }]
            )
    ));

    let tool = serde_json::json!({
        "type": "function_call",
        "call_id": "call",
        "name": "tool",
        "arguments": "{}"
    });
    let replacement = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": tool
    });
    let projected = projected_retained_state_bytes(&state, &replacement, None)
        .expect("project tool replacement");
    apply_ws_json_event_with_limit(&mut state, &replacement, None, u64::MAX, &mut |_| {})
        .expect("replace cited message with tool");
    assert!(matches!(
        state.output_items[0],
        OutputItemAccumulator::ToolCall(_)
    ));
    assert_eq!(state.admitted_retained_state_bytes(), projected);
    assert_eq!(state.logical_retained_bytes(), projected);

    let text_delta = serde_json::json!({
        "type": "response.output_text.delta",
        "output_index": 0,
        "delta": "x"
    });
    let projected = projected_retained_state_bytes(&state, &text_delta, None)
        .expect("project tool replacement");
    apply_ws_json_event_with_limit(&mut state, &text_delta, None, projected, &mut |_| {})
        .expect("replace tool with text at exact limit");
    assert!(matches!(
        state.output_items[0],
        OutputItemAccumulator::Message(_)
    ));
    assert_eq!(state.admitted_retained_state_bytes(), projected);
    assert_eq!(state.logical_retained_bytes(), projected);

    let opaque_item = serde_json::json!({"type": "future_item", "payload": "retained"});
    let opaque_raw = opaque_item.to_string();
    let opaque_event = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": opaque_item
    });
    apply_ws_json_event_with_limit(
        &mut state,
        &opaque_event,
        Some(&opaque_raw),
        u64::MAX,
        &mut |_| {},
    )
    .expect("replace text with opaque item");
    assert!(matches!(
        state.output_items[0],
        OutputItemAccumulator::UnknownProviderItem(_)
    ));

    let text_done = serde_json::json!({
        "type": "response.output_text.done",
        "output_index": 0,
        "text": "done"
    });
    let projected = projected_retained_state_bytes(&state, &text_done, None)
        .expect("project opaque replacement");
    apply_ws_json_event_with_limit(&mut state, &text_done, None, projected, &mut |_| {})
        .expect("replace opaque item with text at exact limit");
    assert!(matches!(
        state.output_items[0],
        OutputItemAccumulator::Message(_)
    ));
    assert_eq!(state.admitted_retained_state_bytes(), projected);
    assert_eq!(state.logical_retained_bytes(), projected);
}

/// Missing raw JSON on completed opaque output is a shape error before retained
/// state accounting, even when the same event would exceed a zero byte limit.
#[test]
fn missing_opaque_raw_json_precedes_websocket_resource_limit() {
    let event = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {"type": "compaction", "encrypted_content": "opaque"}
    });
    let mut state = StreamState::new();
    let mut updates = 0;

    assert!(matches!(
        apply_ws_json_event_with_limit(&mut state, &event, None, 0, &mut |_| updates += 1),
        Err(LlmError::InvalidResponse(_))
    ));
    assert_eq!(updates, 0);
    assert!(state.output_items.is_empty());
    assert_eq!(state.admitted_retained_state_bytes(), 0);
}

/// The production 64 MiB retained-state comparison accepts exact equality and
/// rejects its first excess before changing live semantic output.
#[test]
fn production_retained_state_limit_accepts_equality_and_rejects_first_excess() {
    let event = serde_json::json!({
        "type": "response.output_text.delta",
        "output_index": 0,
        "delta": "x"
    });
    let growth = projected_retained_state_bytes(&StreamState::new(), &event, None)
        .expect("project one-byte delta");
    for excess in [false, true] {
        let mut state = StreamState::new();
        state.commit_retained_state_bytes(MAX_RETAINED_STATE_BYTES - growth + u64::from(excess));
        let result = apply_ws_json_event(&mut state, &event, None, &mut |_| {});
        if excess {
            assert!(matches!(result, Err(LlmError::ResponseResourceLimit)));
            assert!(state.output_items.is_empty());
            assert!(state.assistant_text_bytes() == 0);
        } else {
            result.expect("exact production retained-state equality");
            assert_eq!(
                state.admitted_retained_state_bytes(),
                MAX_RETAINED_STATE_BYTES
            );
        }
    }
}

/// A real socket stream reaches the production retained-state limit exactly;
/// one additional semantic byte fails before mutation and retires both tasks.
#[test]
fn production_stream_reaches_exact_retained_limit_and_retires_on_excess() {
    let response_id = "retained";
    let terminal = serde_json::json!({
        "type": "response.completed",
        "response": {"id": response_id}
    })
    .to_string();
    let fixed = std::mem::size_of::<crate::common::OutputItemAccumulator>() as u64
        + serde_json::to_vec(
            &serde_json::from_str::<serde_json::Value>(&terminal).expect("terminal value"),
        )
        .expect("terminal serialization")
        .len() as u64
        + response_id.len() as u64;
    let remaining = MAX_RETAINED_STATE_BYTES - fixed;
    assert_eq!(remaining % 2, 0, "fixture must admit exact duplicated text");
    let exact_text = usize::try_from(remaining / 2).expect("test text fits usize");

    let frames = |text_len: usize| {
        let mut frames = Vec::new();
        let mut remaining = text_len;
        let mut random = 0x9e37_79b9_7f4a_7c15_u64;
        while remaining != 0 {
            let chunk_len = remaining.min(MAX_WS_EVENT_BYTES - 128);
            let mut chunk = String::with_capacity(chunk_len);
            for _ in 0..chunk_len {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                chunk.push(char::from(b'a' + (random % 26) as u8));
            }
            frames.push(
                serde_json::json!({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "delta": chunk,
                })
                .to_string(),
            );
            remaining -= chunk_len;
        }
        frames.push(terminal.clone());
        frames
    };

    let exact = run_local_resource_script(ServerScript::Frames(frames(exact_text)))
        .0
        .expect("exact production retained-state limit");
    assert_eq!(
        exact.admitted_retained_state_bytes(),
        MAX_RETAINED_STATE_BYTES
    );

    let (result, reader_retired, writer_retired) =
        run_local_resource_script(ServerScript::Frames(frames(exact_text + 1)));
    assert!(matches!(result, Err(LlmError::ResponseResourceLimit)));
    assert!(reader_retired && writer_retired);
}

/// Existing sparse-gap validation keeps precedence over the cumulative
/// retained-state policy, even when state is already at the resource ceiling.
#[test]
fn sparse_reasoning_gap_precedes_retained_state_excess() {
    let mut state = StreamState::new();
    state.commit_retained_state_bytes(MAX_RETAINED_STATE_BYTES);
    let event = serde_json::json!({
        "type": "response.reasoning_summary_text.delta",
        "output_index": super::super::MAX_OUTPUT_SLOT_GROWTH,
        "delta": "would exceed retained state"
    });
    let error = apply_ws_json_event(&mut state, &event, None, &mut |_| {})
        .expect_err("forbidden sparse reasoning gap");
    assert!(matches!(
        error,
        LlmError::InvalidResponse(message) if message == super::super::INVALID_OUTPUT_INDEX
    ));
    assert!(state.reasoning_summaries.is_empty());
}

/// Incremental admission must exactly match the independently measured state
/// across slots, assistant/reasoning/tool text, opaque raw replay, and terminal
/// data without copying the full accumulator for each event.
#[test]
fn retained_state_accounting_covers_every_charged_field_family() {
    let events = [
        r#"{"type":"response.output_text.delta","output_index":0,"delta":"assistant"}"#,
        r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"same-slot","name":"shell"}}"#,
        r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"compaction"}}"#,
        r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"compaction","summary":"retained opaque"}}"#,
        r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"compaction"}}"#,
        r#"{"type":"response.reasoning_summary_text.delta","output_index":1,"delta":"reasoning"}"#,
        r#"{"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"path\":\"/tmp\"}"}"#,
        r#"{"type":"response.output_item.done","output_index":3,"item":{"type":"reasoning","id":"rs_1","encrypted_content":"sealed","summary":[]}}"#,
        r#"{"type":"response.output_item.done","output_index":4,"item":{"type":"future_item","payload":{"keep":"opaque"}}}"#,
        r#"{"type":"response.output_text.delta","output_index":5,"delta":"replace me"}"#,
        r#"{"type":"response.function_call_arguments.delta","output_index":5,"delta":"{\"replacement\":true}"}"#,
        r#"{"type":"response.completed","response":{"id":"terminal","usage":{"input_tokens":1,"output_tokens":2}}}"#,
    ];
    let mut state = StreamState::new();
    for raw in events {
        let event: serde_json::Value = serde_json::from_str(raw).expect("fixture event");
        let exact =
            projected_retained_state_bytes(&state, &event, super::super::raw_output_item_json(raw))
                .expect("project retained state");
        apply_ws_json_event_with_limit(
            &mut state,
            &event,
            super::super::raw_output_item_json(raw),
            exact,
            &mut |_| {},
        )
        .expect("exact per-event admission");
        assert_eq!(
            state.admitted_retained_state_bytes(),
            state.logical_retained_bytes(),
            "accounting drift after {raw}"
        );
    }
}

/// Summary paragraphs charge only their owning item's separator. Exact
/// admission must agree with the retained-byte oracle across items, and the
/// first excess must leave both terminal output and public deltas untouched.
#[test]
fn reasoning_summaries_preserve_exact_retained_state_admission() {
    let mut state = StreamState::new();
    for (event_type, index, text, added_bytes) in [
        ("response.reasoning_summary_part.added", 0, "", 0),
        ("response.reasoning_summary_text.delta", 0, "α", 2),
        ("response.reasoning_summary_part.added", 2, "", 0),
        ("response.reasoning_summary_text.delta", 2, "B", 1),
        ("response.reasoning_summary_part.added", 0, "", 2),
        ("response.reasoning_summary_part.added", 0, "", 0),
        ("response.reasoning_summary_text.delta", 0, "next", 4),
    ] {
        let event = serde_json::json!({
            "type": event_type, "output_index": index, "delta": text
        });
        let before = state.admitted_retained_state_bytes();
        let exact =
            projected_retained_state_bytes(&state, &event, None).expect("project indexed summary");
        assert_eq!(exact, before + added_bytes);
        if added_bytes != 0 {
            let snapshot = state.output_items_snapshot();
            let mut updates = 0;
            assert!(matches!(
                apply_ws_json_event_with_limit(&mut state, &event, None, exact - 1, &mut |_| {
                    updates += 1
                }),
                Err(LlmError::ResponseResourceLimit)
            ));
            assert_eq!(state.output_items_snapshot(), snapshot);
            assert_eq!(state.admitted_retained_state_bytes(), before);
            assert_eq!(updates, 0);
        }
        apply_ws_json_event_with_limit(&mut state, &event, None, exact, &mut |_| {})
            .expect("exact summary admission");
        assert_eq!(
            state.admitted_retained_state_bytes(),
            state.logical_retained_bytes()
        );
    }
}

/// An assistant done event without an extracted raw sidecar must clear and stop
/// charging the older same-slot sidecar while retaining its semantic text.
#[test]
fn retained_state_accounting_matches_message_without_raw_sidecar() {
    let event = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "semantic only"}]
        }
    });
    let mut state = StreamState::new();
    let prior_raw = r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"prior"}],"old_sidecar":true}"#;
    let prior = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": serde_json::from_str::<serde_json::Value>(prior_raw).expect("prior item")
    });
    apply_ws_json_event_with_limit(
        &mut state,
        &prior,
        Some(prior_raw),
        MAX_RETAINED_STATE_BYTES,
        &mut |_| {},
    )
    .expect("seed prior raw sidecar");
    let exact =
        projected_retained_state_bytes(&state, &event, None).expect("project message without raw");
    apply_ws_json_event_with_limit(&mut state, &event, None, exact, &mut |_| {})
        .expect("exact no-sidecar equality");
    assert_eq!(
        state.admitted_retained_state_bytes(),
        state.logical_retained_bytes()
    );
    let Some(OutputItemAccumulator::Message(message)) = state.output_items.first() else {
        panic!("assistant message output");
    };
    assert!(message.responses_raw_json.is_none());
}

/// The provider-data lane has exactly one queued event. Saturation reports
/// backpressure, and retrying after one dequeue preserves both events' order.
#[test]
fn inbound_data_lane_backpressures_without_drop_or_reorder() {
    let (tx, mut rx) = mpsc::channel(1);
    let control = Arc::new(InboundControl::new());
    let sender = InboundSender {
        tx,
        control: Arc::clone(&control),
    };
    let first = InboundEvent::Event {
        read: None,
        text: r#"{"sequence":1}"#.into(),
    };
    let second = InboundEvent::Event {
        read: None,
        text: r#"{"sequence":2}"#.into(),
    };
    sender.tx.try_send(first).expect("sole queue slot");
    let second = sender
        .tx
        .try_send(second)
        .expect_err("second event is backpressured")
        .into_inner();
    let InboundEvent::Event { text: first, .. } = rx.blocking_recv().expect("first event") else {
        panic!("expected first text event");
    };
    sender.tx.try_send(second).expect("slot reopened");
    let InboundEvent::Event { text: second, .. } = rx.blocking_recv().expect("second event") else {
        panic!("expected second text event");
    };
    assert_eq!(first.as_str(), r#"{"sequence":1}"#);
    assert_eq!(second.as_str(), r#"{"sequence":2}"#);
}

/// Sink that accepts request frames but fails the first control-ping write.
struct PingFailSink;

impl futures_util::Sink<Message> for PingFailSink {
    type Error = ();

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        if matches!(item, Message::Ping(_)) {
            Err(())
        } else {
            Ok(())
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

impl WsConn {
    /// Keeps the reader open while the writer fails its first ping.
    pub(in crate::responses) fn with_failing_ping(bearer: String) -> Self {
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (inbound_tx, inbound_rx) = mpsc::channel(1);
        let inbound_control = Arc::new(InboundControl::new());
        let runtime = ws_runtime::handle();
        let reader_abort = runtime
            .spawn(async move {
                let _sender = inbound_tx;
                std::future::pending::<()>().await;
            })
            .abort_handle();
        let writer_abort = runtime
            .spawn(write_loop(
                PingFailSink,
                outbound_rx,
                Arc::clone(&inbound_control),
                Duration::from_millis(10),
                Some(1001),
                None,
                |_| {},
            ))
            .abort_handle();
        Self {
            reported_window: None,
            message_read_timing: Arc::default(),
            diagnostic_epoch: Some(1001),
            outbound_tx,
            inbound_rx,
            inbound_control,
            reader_abort,
            writer_abort,
            opened_at: Instant::now(),
            bearer,
            cached_response_anchor: None,
            prewarm_baseline: None,
            carried_response_bytes: 0,
        }
    }
}

/// The real asynchronous writer-loop ping failure must wake a synchronous turn
/// owner blocked on an otherwise silent response lane, rather than consuming
/// the provider-frame idle timeout.
#[test]
fn async_control_ping_write_failure_wakes_blocked_response_reader() {
    let mut conn = WsConn::with_failing_ping("test-token".to_owned());
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let started = Instant::now();
    let error = match conn.run_turn(
        &config,
        "ap-ping-write-failure",
        &fixture.payload(),
        None,
        &mut NeverAbort,
        &mut |_| {},
        &mut |_| {},
    ) {
        Ok(_) => panic!("control ping write must fail"),
        Err(error) => error,
    };
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "writer control wake must preempt the five-minute idle deadline"
    );
    assert!(matches!(
        error.evidence(),
        Some(
            path_crate_attempt_failure::AttemptFailureEvidence::Transport {
                kind: path_crate_attempt_failure::TransportFailureKind::WebSocketControlPing,
                ..
            }
        )
    ));
}

/// Coalesced cancellation wins over writer failure and provider data without
/// growing a FIFO of local controls.
#[test]
fn cancellation_control_has_priority_over_writer_failure() {
    let control = InboundControl::new();
    control.notify_writer_failure(
        path_crate_attempt_failure::TransportFailureKind::WebSocketControlPing,
    );
    control.notify_abort();
    assert!(matches!(control.take(), Some(InboundControlEvent::Abort)));
    assert!(matches!(
        control.take(),
        Some(InboundControlEvent::WriterFailure(
            path_crate_attempt_failure::TransportFailureKind::WebSocketControlPing
        ))
    ));
    assert!(control.take().is_none(), "each coalesced fact drains once");
}

/// A local writer failure is read from the independent control path before an
/// already queued provider completion can mutate or successfully end the turn.
#[test]
fn writer_failure_preempts_queued_provider_data() {
    let (mut conn, inbound_tx, _outbound_rx) = test_ws_conn();
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.completed","response":{"id":"must-not-commit"}}"#.into(),
        })
        .expect("queue provider completion");
    conn.inbound_control
        .notify_writer_failure(path_crate_attempt_failure::TransportFailureKind::Send);
    conn.inbound_control.notify_abort();
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let mut updates = 0;
    let error = match conn.run_turn(
        &config,
        "ap-writer-priority",
        &fixture.payload(),
        None,
        &mut NeverAbort,
        &mut |_| {},
        &mut |_| updates += 1,
    ) {
        Ok(_) => panic!("writer failure must preempt completion"),
        Err(error) => error,
    };
    assert!(matches!(error.root_error(), LlmError::HttpStatus(0, _)));
    assert_eq!(updates, 0);
}

/// Confirmed cancellation at receive-owner registration must preempt a queued
/// provider completion before the bounded lane is dequeued.
#[test]
fn cancellation_preempts_queued_provider_data() {
    let (mut conn, inbound_tx, mut outbound_rx) = test_ws_conn();
    inbound_tx
        .send_blocking(InboundEvent::Event {
            read: None,
            text: r#"{"type":"response.completed","response":{"id":"must-not-commit"}}"#.into(),
        })
        .expect("queue provider completion");
    let config = test_responses_config();
    let fixture = PromptFixture::new();
    let aborted = Arc::new(AtomicBool::new(false));
    let registered = Arc::new(AtomicBool::new(false));
    let mut abort = AbortOnWakerRegistration {
        aborted: Arc::clone(&aborted),
        registered: Arc::clone(&registered),
    };
    let expected =
        serde_json::to_string(&build_ws_envelope(&config, &fixture.payload(), None, None))
            .expect("expected response.create request");
    let mut updates = 0;
    let result = conn.run_turn(
        &config,
        "ap-cancel-priority",
        &fixture.payload(),
        None,
        &mut abort,
        &mut |_| {},
        &mut |_| updates += 1,
    );

    assert!(
        registered.load(Ordering::SeqCst),
        "the receive owner must register its cancellation wake callback"
    );
    assert!(
        aborted.load(Ordering::SeqCst),
        "registration must publish authoritative cancellation"
    );
    let WsCommand::SendText(request, _) = outbound_rx.try_recv().expect("writer request enqueue");
    assert_eq!(
        request, expected,
        "enqueue the expected response.create request"
    );
    let request: serde_json::Value =
        serde_json::from_str(&request).expect("valid response.create request");
    assert_eq!(request["type"], "response.create");
    assert!(matches!(
        outbound_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(result, Err(LlmError::Canceled)));
    assert_eq!(updates, 0, "cancellation must not publish provider updates");
    assert!(
        conn.cached_response_anchor.is_none(),
        "cancellation must not install a successful response anchor"
    );
    let InboundEvent::Event { read, text } = conn
        .inbound_rx
        .try_recv()
        .expect("queued provider completion remains available")
    else {
        panic!("queued provider completion must remain a text event");
    };
    assert!(read.is_none());
    assert_eq!(
        text.as_str(),
        r#"{"type":"response.completed","response":{"id":"must-not-commit"}}"#
    );
}

/// Quota parsing is mode-independent: standard and Lite WebSocket turns both
/// surface the official nameless default-pool event.
#[test]
fn ws_turn_surfaces_nameless_default_quota_in_both_modes() {
    for (model_id, mode) in [
        ("gpt-test", ResponsesMode::Standard),
        ("gpt-5.6-sol", ResponsesMode::LiteCompatibility),
    ] {
        let (mut conn, inbound_tx, mut outbound_rx) = test_ws_conn();
        let mut config = test_responses_config();
        config.model_id = model_id.to_owned();
        config.mode = mode;
        let fixture = PromptFixture::new();
        let request = fixture.payload();
        let mut abort = NeverAbort;
        let mut observed_limit = None;

        for text in [
            r#"{"type":"codex.rate_limits","plan_type":"plus","rate_limits":{"secondary":{"used_percent":45,"window_minutes":10080,"reset_at":1700600000}}}"#,
            r#"{"type":"response.completed","response":{"id":"resp_quota"}}"#,
        ] {
            inbound_tx
                .send_blocking(InboundEvent::Event {
                    text: text.into(),
                    read: None,
                })
                .expect("queue WS fixture frame");
        }

        conn.run_turn(
            &config,
            "ap-ws-quota",
            &request,
            None,
            &mut abort,
            &mut |_| {},
            &mut |state| {
                if let Some(observation) = state.quota_observation.as_ref() {
                    observed_limit = observation
                        .active_limit_id
                        .as_ref()
                        .map(ToString::to_string);
                }
            },
        )
        .expect("completed WS turn");
        assert_eq!(observed_limit.as_deref(), Some("codex"), "{model_id}");
        let WsCommand::SendText(request_text, _) =
            outbound_rx.try_recv().expect("sent WS request envelope");
        let request_json: serde_json::Value =
            serde_json::from_str(&request_text).expect("valid WS request envelope");
        let lite_marker = request_json
            .pointer("/client_metadata/ws_request_header_x_openai_internal_codex_responses_lite")
            .and_then(serde_json::Value::as_str);
        assert_eq!(
            lite_marker,
            mode.is_lite_compatibility().then_some("true"),
            "{model_id}"
        );
    }
}

/// A missing Unix endpoint must never fall back to the HTTP authority.
#[cfg(unix)]
#[test]
fn forwarded_chatgpt_connection_failure_stays_on_unix() {
    let root = tempfile::tempdir_in("/tmp").expect("root");
    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("canary");
    listener.set_nonblocking(true).expect("nonblocking");
    let mut config = test_responses_config();
    config.base_url = format!("http://{}/v1", listener.local_addr().expect("address"));
    config.forwarded_socket = Some(root.path().join("missing"));
    let error = outbound_error(WsConn::connect_with_timeout(
        &config,
        "thread",
        &crate::test_network_policy(),
        &mut NeverAbort,
        Duration::from_secs(2),
    ));
    assert_eq!(error.route(), tau_provider::OutboundRouteKind::UnixSocket);
    assert_eq!(
        listener.accept().expect_err("no TCP").kind(),
        std::io::ErrorKind::WouldBlock
    );
}

/// Admission must charge the first fragment id as well as replacement input,
/// including when a final snapshot is smaller than the already-admitted draft.
#[test]
fn tool_reconciliation_retained_limit_matches_live_slots() {
    use serde_json::json;
    for input in ["", "a", "a much longer replacement than the draft"] {
        let mut measured = StreamState::new();
        let mut admitted = StreamState::new();
        for event in [
            json!({"type":"response.custom_tool_call_input.delta","item_id":"item","delta":"draft"}),
            json!({"type":"response.output_item.added","item":{"type":"custom_tool_call","name":"run","call_id":"call"}}),
            json!({"type":"response.output_item.done","item":{"type":"custom_tool_call","id":"item","input":input,"status":"completed","future":42}}),
        ] {
            apply_parsed_json_event(&mut measured, &event, None, &mut |_| {})
                .expect("accept exact projection");
            let exact = measured.logical_retained_bytes();
            let before = admitted.logical_retained_bytes();
            let error =
                apply_ws_json_event_with_limit(&mut admitted, &event, None, exact - 1, &mut |_| {
                    panic!("published over limit")
                })
                .expect_err("over limit");
            assert!(matches!(error, LlmError::ResponseResourceLimit));
            assert_eq!(admitted.logical_retained_bytes(), before);
            apply_ws_json_event_with_limit(&mut admitted, &event, None, exact, &mut |_| {})
                .expect("accept exact projection");
            assert_eq!(admitted.admitted_retained_state_bytes(), exact);
            assert_eq!(admitted.logical_retained_bytes(), exact);
        }
    }
}

#[test]
fn silent_completion_is_history_not_progress_or_continuation() {
    let added = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":""}]}}"#;
    let stub = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","phase":"final_answer","content":[]}}"#;
    let done = r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":""}]}}"#;
    for events in [&[added][..], &[added, stub], &[added, stub, done, done]] {
        let state =
            replay_messages(crate::ResponseMode::Ordinary, events).expect("ordinary stream");
        assert!(!state.has_semantic_progress());
        assert!(!state.has_timed_semantic_output());
        assert!(!state.requests_continuation());
        assert_eq!(state.aggregate_assistant_text(), "");
        assert_eq!(
            state.into_output_items().len(),
            usize::from(events.contains(&done))
        );
    }
}

/// The retained limit charges the entire message, including suffixes first
/// observed at part completion, before publishing any change.
#[test]
fn multipart_text_admission_and_item_authority() {
    let mut state = StreamState::new();
    for (index, delta, done, expected) in [
        (0, "α", "α", "α"),
        (1, "be", "beta", "αbeta"),
        (3, "!", "!", "αbeta!"),
    ] {
        let chunk = serde_json::json!({"type":"response.output_text.delta","content_index":index,"delta":delta});
        apply_ws_json_event_with_limit(&mut state, &chunk, None, u64::MAX, &mut |_| {})
            .expect("text delta");
        let before = state.aggregate_assistant_text();
        let bytes = state.logical_retained_bytes();
        assert_eq!(bytes, state.admitted_retained_state_bytes());
        let snapshot = serde_json::json!({"type":"response.output_text.done","content_index":index,"text":done});
        let exact = bytes + 2 * (done.len() - delta.len()) as u64;
        assert!(matches!(
            apply_ws_json_event_with_limit(
                &mut state,
                &snapshot,
                None,
                exact - 1,
                &mut |_| panic!("published rejected text")
            ),
            Err(LlmError::ResponseResourceLimit)
        ));
        assert_eq!(state.aggregate_assistant_text(), before);
        assert_eq!(state.admitted_retained_state_bytes(), bytes);
        apply_ws_json_event_with_limit(&mut state, &snapshot, None, exact, &mut |_| {})
            .expect("part snapshot");
        assert_eq!(state.aggregate_assistant_text(), expected);
        assert_eq!(state.logical_retained_bytes(), exact);
        assert_eq!(state.admitted_retained_state_bytes(), exact);
    }
    for (index, text, expected) in [(2, "π", "αbetaπ!"), (1, "B", "αBπ!"), (3, "!!", "αBπ!!")]
    {
        let event = serde_json::json!({"type":"response.output_text.done","content_index":index,"text":text});
        apply_ws_json_event_with_limit(&mut state, &event, None, u64::MAX, &mut |_| {})
            .expect("corrected part");
        assert_eq!(state.aggregate_assistant_text(), expected);
        assert_eq!(
            state.logical_retained_bytes(),
            state.admitted_retained_state_bytes()
        );
    }
    let item = serde_json::json!({"type":"message","role":"assistant","content":[
        {"type":"output_text","text":"αB"},{"type":"output_text","text":"π!"}
    ]});
    let event = serde_json::json!({"type":"response.output_item.done","item":item});
    apply_ws_json_event_with_limit(
        &mut state,
        &event,
        Some(&item.to_string()),
        u64::MAX,
        &mut |_| {},
    )
    .expect("final item");
    let duplicate =
        serde_json::json!({"type":"response.output_text.done","content_index":3,"text":"!!"});
    apply_ws_json_event_with_limit(&mut state, &duplicate, None, u64::MAX, &mut |_| {})
        .expect("late part");
    assert_eq!(state.aggregate_assistant_text(), "αBπ!");
    assert_eq!(
        state.logical_retained_bytes(),
        state.admitted_retained_state_bytes()
    );
    assert_eq!(state.into_output_items().len(), 1);
}

#[test]
fn multipart_text_can_be_cleared_by_a_silent_final_item() {
    let mut state = StreamState::new();
    for index in 0..2 {
        let chunk = serde_json::json!({"type":"response.output_text.delta","content_index":index,"delta":"alpha"});
        apply_ws_json_event_with_limit(&mut state, &chunk, None, u64::MAX, &mut |_| {})
            .expect("part");
    }
    let item = serde_json::json!({"type":"message","role":"assistant","content":[
        {"type":"output_text","text":""}
    ]});
    let event = serde_json::json!({"type":"response.output_item.done","item":item});
    let raw = item.to_string();
    let exact = (std::mem::size_of::<OutputItemAccumulator>() + raw.len()) as u64;
    apply_ws_json_event_with_limit(&mut state, &event, Some(&raw), exact, &mut |_| {})
        .expect("silent final");
    assert_eq!(state.logical_retained_bytes(), exact);
    assert_eq!(state.admitted_retained_state_bytes(), exact);
    assert_eq!(state.aggregate_assistant_text(), "");
    assert_eq!(state.into_output_items().len(), 1);
}
