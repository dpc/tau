//! ChatGPT/Codex Responses API client.
//!
//! Ordinary inference uses the pooled [`ws`] transport exclusively. HTTPS is
//! retained only for the unary compact operation.
#![allow(dead_code)]

mod codex_response_wake_generation;
mod compact_failure_capture;
mod compact_stream;
mod replay_text;
mod response_capture;
mod web_activity;

use std::time::{Duration, Instant, SystemTime};
use std::{
    io as path_std_io, sync as path_std_sync, thread as path_std_thread, time as path_std_time,
};

use base64::{Engine as _, engine as path_base64_engine};
use reqwest::header as path_reqwest_header;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tau_proto::{
    ContentPart, ContextItem, ContextRole, MessageItem, ResponsesToolCallEnvelope, ToolCallItem,
    ToolResultItem, ToolResultStatus,
};
use tau_provider::{
    debug_capture_writer as path_tau_provider_debug_capture_writer,
    private_attempt_trace as private_trace,
};
use tokio::{runtime as path_tokio_runtime, sync as path_tokio_sync};

use self::codex_response_wake_generation::CodexResponseWakeGeneration;
use crate::canonical_identifier::CanonicalIdentifierFamily;
use crate::common::{
    LlmError, OutputItemAccumulator, PromptPayload, StreamState, cbor_to_json,
    citation_retained_payload_bytes, effort_wire, json_to_cbor, output_item_retained_payload_bytes,
};
use crate::decoded_event::DecodedEvent;
use crate::request_rejection_reason::RequestRejectionReason;
use crate::{TurnAbort, attempt_failure as path_crate_attempt_failure};

#[cfg(test)]
/// Test callback that observes one item at canonical anchor serialization.
type FingerprintItemObserver = Box<dyn for<'a> FnMut(BorrowedContextItem<'a>)>;

#[cfg(test)]
thread_local! {
    /// Test-only observer for the exact canonical items serialized into anchors.
    static FINGERPRINT_ITEM_OBSERVER:
        std::cell::RefCell<Option<FingerprintItemObserver>> = const {
            std::cell::RefCell::new(None)
        };
}

#[cfg(test)]
/// Runs one production anchor path while observing the exact items presented to
/// canonical fingerprint serialization.
fn with_fingerprint_item_observer<R>(
    observer: impl for<'a> FnMut(BorrowedContextItem<'a>) + 'static,
    run: impl FnOnce() -> R,
) -> R {
    struct ObserverGuard(Option<FingerprintItemObserver>);

    impl Drop for ObserverGuard {
        fn drop(&mut self) {
            FINGERPRINT_ITEM_OBSERVER.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }

    let previous = FINGERPRINT_ITEM_OBSERVER.with(|slot| slot.replace(Some(Box::new(observer))));
    let _guard = ObserverGuard(previous);
    run()
}

pub mod pool;
/// Native transport for dedicated forwarding pairs.
pub mod relay;
pub mod ws;
pub mod ws_runtime;

// Keep at zero per `GATE-no-backward-compatibility`.
const PROVIDER_STREAM_CASSETTE_VERSION: u32 = 0;
const MAX_PROVIDER_CASSETTE_EVENTS: usize = 1024;
const MAX_PROVIDER_CASSETTE_FRAME_BYTES: usize = 256 * 1024;
const MAX_PROVIDER_CASSETTE_DELTA_MICROS: u64 = 300_000_000;
const MAX_PROVIDER_CASSETTE_RAW_BYTES: usize = 768 * 1024;
const MAX_OUTPUT_SLOT_GROWTH: usize = 1024;
const INVALID_OUTPUT_INDEX: &str = "provider output index advances beyond the sparse-slot limit";
const RESPONSES_LITE_HEADER: &str = "X-OpenAI-Internal-Codex-Responses-Lite";
/// Default idle watchdog for live provider streaming turns.
///
/// This is intentionally an idle timeout, not an absolute turn timeout: long
/// responses may continue for longer than this as long as the upstream keeps
/// producing WebSocket frames. Five minutes matches the operator
/// guidance for stalled provider streams while leaving legitimate slow
/// reasoning/generation room.
pub(crate) const DEFAULT_PROVIDER_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_REQUEST_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const MAX_REQUEST_IMAGE_DATA_URL_BYTES: usize = 32 * 1024 * 1024;
const MAX_COMPACT_HTTP_THREADS: usize = 4;
const MAX_COMPACT_SUCCESS_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct CompactTransportState {
    active: usize,
    wake_generation: CodexResponseWakeGeneration,
}

struct CompactTransportPermit;

impl Drop for CompactTransportPermit {
    fn drop(&mut self) {
        let (state, changed) = compact_transport_gate();
        if let Ok(mut state) = state.lock() {
            state.active = state.active.saturating_sub(1);
            state.wake_generation.advance();
            changed.notify_all();
        }
    }
}

fn compact_transport_gate() -> &'static (std::sync::Mutex<CompactTransportState>, std::sync::Condvar)
{
    static GATE: std::sync::OnceLock<(
        std::sync::Mutex<CompactTransportState>,
        std::sync::Condvar,
    )> = path_std_sync::OnceLock::new();
    GATE.get_or_init(|| {
        (
            path_std_sync::Mutex::new(CompactTransportState::default()),
            path_std_sync::Condvar::new(),
        )
    })
}

fn acquire_compact_transport(
    abort: &mut impl TurnAbort,
) -> Result<CompactTransportPermit, LlmError> {
    let (state, changed) = compact_transport_gate();
    let _abort_waker = abort.register_waker(path_std_sync::Arc::new(|| {
        let (state, changed) = compact_transport_gate();
        if let Ok(mut state) = state.lock() {
            state.wake_generation.advance();
            changed.notify_all();
        }
    }));
    let mut state = state
        .lock()
        .map_err(|_| LlmError::InvalidResponse("compact transport lock poisoned".to_owned()))?;
    while state.active >= MAX_COMPACT_HTTP_THREADS && !abort.is_aborted() {
        let generation = state.wake_generation;
        while state.active >= MAX_COMPACT_HTTP_THREADS
            && state.wake_generation == generation
            && !abort.is_aborted()
        {
            state = changed.wait(state).map_err(|_| {
                LlmError::InvalidResponse("compact transport lock poisoned".to_owned())
            })?;
        }
    }
    if abort.is_aborted() {
        return Err(LlmError::Canceled);
    }
    state.active += 1;
    Ok(CompactTransportPermit)
}

#[derive(Default)]
struct CompactCompletion {
    result: Option<Result<String, LlmError>>,
    canceled: bool,
}

/// Test-only barrier that can hold a compact worker at its exit boundary.
#[cfg(test)]
struct CompactWorkerExitGate {
    /// Announces that network ownership has ended.
    reached: path_std_sync::mpsc::SyncSender<()>,
    /// Releases the worker so its join may complete.
    release: path_std_sync::mpsc::Receiver<()>,
}
/// Startup-selected ChatGPT Responses protocol contract.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResponsesMode {
    /// Standard Responses request lowering with ordinary parallel tool calls.
    #[default]
    Standard,
    /// Responses Lite lowering for code mode on supported models.
    LiteCompatibility,
}

impl ResponsesMode {
    /// Returns whether this mode uses the Responses Lite wire contract.
    #[must_use]
    pub const fn is_lite_compatibility(self) -> bool {
        matches!(self, Self::LiteCompatibility)
    }

    /// Stable cache and connection-pool identity component for this mode.
    pub(crate) const fn cache_identity(self) -> &'static str {
        match self {
            Self::Standard => "responses-surface:standard",
            Self::LiteCompatibility => "responses-surface:lite-compatibility",
        }
    }
}

fn responses_url(base_url: &str) -> String {
    format!("{}/codex/responses", base_url.trim_end_matches('/'))
}

fn compact_url(base_url: &str) -> String {
    format!("{}/compact", responses_url(base_url))
}

/// Versioned successful Responses request and raw event stream evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderStreamCassette {
    /// Provider-owned cassette schema version.
    version: u32,
    /// Redacted request projection matched before replay.
    request: serde_json::Value,
    /// Ordered bounded provider frames.
    stream: ProviderRawEventStream,
}

/// Ordered raw provider frames retained for production-parser replay.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProviderRawEventStream {
    /// Frames in transport receive order.
    raw_events: Vec<ProviderRawEvent>,
}

/// One bounded raw provider frame and its observed relative delay.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderRawEvent {
    /// Observed delay retained as evidence and bounded, but ignored for CI
    /// timing.
    delta_micros: u64,
    /// Original WebSocket JSON text frame.
    raw: String,
}

pub(super) fn record_provider_raw_event_after(
    stream: &mut ProviderRawEventStream,
    delta: Duration,
    raw: impl Into<String>,
) -> Result<(), LlmError> {
    let event = ProviderRawEvent {
        delta_micros: duration_micros_u64(delta),
        raw: raw.into(),
    };
    let within_limits = stream.raw_events.len() < MAX_PROVIDER_CASSETTE_EVENTS
        && event.raw.len() <= MAX_PROVIDER_CASSETTE_FRAME_BYTES
        && event.delta_micros <= MAX_PROVIDER_CASSETTE_DELTA_MICROS
        && stream
            .raw_events
            .iter()
            .map(|existing| existing.raw.len())
            .sum::<usize>()
            .saturating_add(event.raw.len())
            <= MAX_PROVIDER_CASSETTE_RAW_BYTES;
    if !within_limits {
        return Err(invalid_provider_cassette(
            "recording",
            "provider stream exceeds recording limits",
        ));
    }
    stream.raw_events.push(event);
    Ok(())
}

/// Config for the ChatGPT/Codex Responses API.
#[derive(Clone)]
pub struct ResponsesConfig {
    /// Ordinary inference application-message idle limit; not a transport
    /// heartbeat.
    pub application_idle_timeout: Duration,
    /// Filename-derived provider namespace owning this connection generation.
    pub profile_namespace: tau_proto::ProviderName,
    /// Startup-stable Responses protocol contract for this profile/model route.
    pub mode: ResponsesMode,
    /// Base URL for the selected surface, without the final Responses path.
    pub base_url: String,
    /// Exclusive keyless Unix transport for a shell-projected provider.
    pub forwarded_socket: Option<std::path::PathBuf>,
    /// Bearer credential to send in the `Authorization` header.
    pub api_key: String,
    /// Upstream model id without the Tau provider namespace.
    pub model_id: String,
    /// Raw token context window for the selected upstream model, before
    /// applying the provider's effective-window safety margin.
    pub raw_context_window: tau_proto::TokenCount,
    /// `chatgpt-account-id` header extracted from JWT.
    pub account_id: Option<String>,
    /// Whether the provider's API accepts a `reasoning.effort` field.
    pub supports_reasoning_effort: bool,
    /// Whether the provider's API accepts `reasoning.summary` and
    /// streams `response.reasoning_summary_text.*` events.
    pub supports_reasoning_summary: bool,
    /// Whether the provider's API accepts a `text.verbosity` field
    /// (OpenAI Responses on GPT-5+).
    pub supports_verbosity: bool,
    /// Whether the provider returns `reasoning` output items with a
    /// replayable `encrypted_content` field when the request body
    /// asks for `include: ["reasoning.encrypted_content"]`. Currently
    /// the Codex Responses backend on `gpt-5.3-codex+`. When on:
    /// 1. The request body sets `include: ["reasoning.encrypted_content"]` so
    ///    the model's reasoning output items carry the encrypted blob the
    ///    harness can replay verbatim.
    /// 2. The Responses parser captures each `reasoning` output item's full
    ///    JSON on `response.output_item.done` and forwards it as an ordered
    ///    `ContextItem::Reasoning` in `ProviderResponseFinished.output_items`.
    ///
    /// When off, no `include` field is sent and reasoning items are
    /// not captured. Pi calls this "encrypted reasoning replay"; it's
    /// what keeps the model's reasoning continuity intact across a
    /// broken chain (reconnect, fork, fingerprint mismatch) without
    /// having to actually re-derive it from the visible transcript.
    pub supports_encrypted_reasoning: bool,
    /// Whether this provider supports server-side context compaction.
    pub supports_compaction: bool,
    /// Whether this provider accepts the `prompt_cache_key` field.
    /// The wire key is derived per `(base_url, mode, agent lifetime)` and is
    /// stable across prompt originators for the same target agent.
    pub supports_prompt_cache_key: bool,
}

impl std::fmt::Debug for ResponsesConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResponsesConfig")
            .field("profile_namespace", &self.profile_namespace.as_str())
            .field("mode", &self.mode)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key)
            .field("model_id", &self.model_id)
            .field("raw_context_window", &self.raw_context_window)
            .field("account_id", &self.account_id)
            .field("supports_reasoning_effort", &self.supports_reasoning_effort)
            .field(
                "supports_reasoning_summary",
                &self.supports_reasoning_summary,
            )
            .field("supports_verbosity", &self.supports_verbosity)
            .field(
                "supports_encrypted_reasoning",
                &self.supports_encrypted_reasoning,
            )
            .field("supports_compaction", &self.supports_compaction)
            .field("supports_prompt_cache_key", &self.supports_prompt_cache_key)
            .finish()
    }
}

/// Serialize and submit the exact Responses request body Tau is about to send.
///
/// This records the full prompt transcript, including tool results. It never
/// writes credentials or request headers. The harness eventually writes the
/// opaque compressed artifact under the attributed session debug directory:
///
/// `~/.local/state/tau/sessions/<session_id>/debug/provider-requests/`.
///
/// Return does not imply persistence. Serialization remains local and fallible,
/// but bounded queue admission is
/// immediate. Compression runs on the Provider capture worker; harness
/// filesystem I/O runs on its separate bounded worker.
pub(super) fn maybe_debug_submit_provider_request(
    agent_prompt_id: &str,
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    transport: tau_proto::ProviderBackendTransport,
    correlation: Option<crate::attempt_failure::DispatchCorrelation>,
    body: &impl Serialize,
) {
    maybe_debug_submit_provider_request_with(
        agent_prompt_id,
        config,
        request,
        transport,
        correlation,
        body,
        tau_provider::debug_capture_writer::submit_provider_debug_capture,
    );
}

/// Applies debug-capture policy and submits through an injected sink.
pub(super) fn maybe_debug_submit_provider_request_with(
    agent_prompt_id: &str,
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    transport: tau_proto::ProviderBackendTransport,
    correlation: Option<crate::attempt_failure::DispatchCorrelation>,
    body: &impl Serialize,
    submit: impl FnOnce(tau_provider::debug_capture_writer::ProviderDebugCapture),
) {
    if !request.debug_provider_requests {
        return;
    }
    if let Err(error) = serialize_and_submit_provider_request_with(
        agent_prompt_id,
        config,
        request,
        transport,
        correlation,
        body,
        submit,
    ) {
        tracing::warn!(
            target: crate::LOG_TARGET,
            session_id = %request.session_id,
            agent_prompt_id,
            "failed to serialize provider request debug capture: {error}",
        );
    }
}

fn serialize_and_submit_provider_request_with(
    agent_prompt_id: &str,
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    transport: tau_proto::ProviderBackendTransport,
    correlation: Option<crate::attempt_failure::DispatchCorrelation>,
    body: &impl Serialize,
    submit: impl FnOnce(tau_provider::debug_capture_writer::ProviderDebugCapture),
) -> serde_json::Result<()> {
    if !request.debug_provider_requests {
        return Ok(());
    }
    let transport_label = provider_backend_transport_label(transport);
    let mut body = serde_json::to_value(body)?;
    redact_image_data_urls(&mut body);
    let mut metadata = serde_json::json!({
        "session_id": request.session_id,
        "agent_prompt_id": agent_prompt_id,
        "transport": transport_label,
        "backend": "responses",
        "model": config.model_id,
        "context_item_count": request.context.flatten_iter().count(),
        "tool_count": request.tools.len(),
        "tool_choice": request.tool_choice,
        "body": body,
    });
    if let Some(correlation) = correlation {
        metadata["logical_attempt"] = correlation.logical_attempt().into();
        metadata["wire_dispatch_index"] = serde_json::to_value(
            (correlation.wire_dispatch_index() > 0).then_some(correlation.wire_dispatch_index()),
        )?;
        if let Some(diagnostic) = correlation.diagnostic.as_ref() {
            metadata["attempt_id"] = serde_json::to_value(diagnostic.id)?;
        }
    }
    let Ok(agent_prompt_id) = tau_proto::AgentPromptId::parse(agent_prompt_id) else {
        tracing::warn!(
            target: crate::LOG_TARGET,
            "invalid provider debug capture prompt id; dropping capture"
        );
        return Ok(());
    };
    submit(
        path_tau_provider_debug_capture_writer::ProviderDebugCapture::new(
            request.session_id.clone(),
            agent_prompt_id,
            match transport {
                tau_proto::ProviderBackendTransport::HttpSse => {
                    path_tau_provider_debug_capture_writer::ProviderDebugCaptureClass::HttpSseRequest
                }
                tau_proto::ProviderBackendTransport::Websocket => {
                    path_tau_provider_debug_capture_writer::ProviderDebugCaptureClass::WebsocketRequest
                }
            },
            serde_json::to_vec_pretty(&metadata)?,
        ),
    );
    Ok(())
}

/// Calls the unary Responses compact endpoint and returns its ordered
/// replacement window.
///
/// # Errors
///
/// Returns a typed cancellation, configuration, outbound, HTTP-status, size,
/// decoding, or response-validation error. Cancellation joins the request
/// worker before returning, so no late compact result can be published.
pub fn responses_compact(
    agent_prompt_id: &str,
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    abort: &mut impl TurnAbort,
    network: std::sync::Arc<tau_provider::OutboundNetworkPolicy>,
) -> Result<Vec<ContextItem>, LlmError> {
    let mut private_trace = private_trace::AttemptTrace::selected(
        private_trace::Backend::Codex,
        private_trace::Transport::HttpUnary,
    );
    if abort.is_aborted() {
        if let Some(trace) = private_trace.take() {
            trace.finish(private_trace::Outcome::Canceled);
        }
        return Err(LlmError::Canceled);
    }
    let body = build_compact_request(config, request)?;
    if let Some(trace) = private_trace.as_mut() {
        trace.lowering_finished();
    }
    let result = send_compact_request_observed(
        agent_prompt_id,
        config,
        request,
        abort,
        body,
        network,
        &mut private_trace,
    );
    if let Some(trace) = private_trace.take() {
        let outcome = match &result {
            Ok(_) => private_trace::Outcome::Completed,
            Err(LlmError::Canceled) => private_trace::Outcome::Canceled,
            Err(error) if error.retry_decision().is_some() => private_trace::Outcome::Retryable,
            Err(_) => private_trace::Outcome::Failed,
        };
        trace.finish(outcome);
    }
    result
}

fn build_compact_request(
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
) -> Result<serde_json::Value, LlmError> {
    require_resolved_images(config, request.context)?;
    // The retired unary schema carries its prompt separately from input.
    let history = PromptPayload {
        system_prompt: "",
        ..*request
    };
    let cached_response_anchor = CachedResponseAnchor::latest_from_context(&history);
    let ordinary = build_request(config, &history, cached_response_anchor.as_ref());
    let mut input = serde_json::to_value(ordinary.input)
        .map_err(LlmError::Json)?
        .as_array()
        .cloned()
        .expect("Responses input serializes as an array");
    input.retain(|item| item["type"] != "compaction_trigger");
    if config.mode.is_lite_compatibility() {
        input.retain(|item| {
            item["type"] != "additional_tools"
                && !(item["type"] == "message" && item["role"] == "developer")
        });
    }
    let mut tools = request
        .tools
        .iter()
        .map(convert_tool_definition)
        .collect::<Vec<_>>();
    if !config.mode.is_lite_compatibility() {
        tools.extend(
            request
                .hosted_tools
                .iter()
                .map(convert_hosted_tool_definition),
        );
    }
    if !tools.is_empty() {
        input.insert(
            0,
            serde_json::json!({
                "type": "additional_tools",
                "role": "developer",
                "tools": tools,
            }),
        );
    }
    serde_json::to_value(CompactRequest {
        model: ordinary.model,
        instructions: (!request.system_prompt.is_empty()).then(|| request.system_prompt.to_owned()),
        input,
        previous_response_id: ordinary.previous_response_id,
        prompt_cache_key: ordinary.prompt_cache_key,
        service_tier: ordinary.service_tier,
    })
    .map_err(LlmError::Json)
}

fn send_compact_request(
    agent_prompt_id: &str,
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    abort: &mut impl TurnAbort,
    body: serde_json::Value,
    network: std::sync::Arc<tau_provider::OutboundNetworkPolicy>,
) -> Result<Vec<ContextItem>, LlmError> {
    send_compact_request_observed(
        agent_prompt_id,
        config,
        request,
        abort,
        body,
        network,
        &mut None,
    )
}

/// Observed unary compact path preserving the plain helper.
fn send_compact_request_observed(
    agent_prompt_id: &str,
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    abort: &mut impl TurnAbort,
    body: serde_json::Value,
    network: std::sync::Arc<tau_provider::OutboundNetworkPolicy>,
    private_trace: &mut Option<private_trace::AttemptTrace>,
) -> Result<Vec<ContextItem>, LlmError> {
    send_compact_request_inner(
        agent_prompt_id,
        config,
        request,
        abort,
        body,
        network,
        private_trace,
        #[cfg(test)]
        None,
    )
}

/// Implements compact worker ownership with an optional test-only exit barrier.
#[allow(
    clippy::too_many_arguments,
    reason = "private observation follows compact worker ownership"
)]
fn send_compact_request_inner(
    agent_prompt_id: &str,
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    abort: &mut impl TurnAbort,
    body: serde_json::Value,
    network: std::sync::Arc<tau_provider::OutboundNetworkPolicy>,
    private_trace: &mut Option<private_trace::AttemptTrace>,
    #[cfg(test)] worker_exit_gate: Option<CompactWorkerExitGate>,
) -> Result<Vec<ContextItem>, LlmError> {
    let capture_started = private_trace::started(private_trace);
    maybe_debug_submit_provider_request(
        agent_prompt_id,
        config,
        request,
        tau_proto::ProviderBackendTransport::HttpSse,
        None,
        &body,
    );
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), capture_started) {
        trace.capture_finished(started);
    }
    let serialization_started = private_trace::started(private_trace);
    let body_str = serde_json::to_string(&body).map_err(LlmError::Json)?;
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), serialization_started) {
        trace.serialization_finished(started, body_str.len());
    }
    let pool_started = private_trace::started(private_trace);
    let permit = acquire_compact_transport(abort);
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), pool_started) {
        trace.pool_wait_finished(started);
    }
    let permit = permit?;
    let thread_id = request.prompt_cache_key(&config.base_url, config.mode);
    let failure_capture = compact_failure_capture::CompactFailureCaptureContext::new(
        agent_prompt_id,
        config,
        request,
    );
    let config = config.clone();
    let completion = path_std_sync::Arc::new((
        path_std_sync::Mutex::new(CompactCompletion::default()),
        path_std_sync::Condvar::new(),
    ));
    let cancel_notify = path_std_sync::Arc::new(path_tokio_sync::Notify::new());
    let _abort_waker = register_compact_abort_waker(abort, &completion, &cancel_notify)?;
    let mut worker_trace = private_trace.take();
    let network_completion = path_std_sync::Arc::clone(&completion);
    let network_cancel = path_std_sync::Arc::clone(&cancel_notify);
    let worker = path_std_thread::Builder::new()
        .name("responses-compact-http".to_owned())
        .spawn(move || {
            let _permit = permit;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                compact_http_request(
                    &config,
                    &thread_id,
                    &body_str,
                    &network,
                    &network_cancel,
                    &failure_capture,
                    &mut worker_trace,
                )
            }))
            .unwrap_or_else(|_| {
                Err(LlmError::InvalidResponse(
                    "compact HTTP worker panicked".to_owned(),
                ))
            });
            #[cfg(test)]
            if let Some(gate) = worker_exit_gate {
                gate.reached.send(()).expect("compact exit observer");
                gate.release
                    .recv_timeout(Duration::from_secs(2))
                    .expect("bounded compact exit release");
            }
            let (result_slot, changed) = &*network_completion;
            if let Ok(mut slot) = result_slot.lock() {
                slot.result = Some(result);
                changed.notify_all();
            }
            worker_trace
        })
        .map_err(LlmError::Io)?;
    let (result_slot, changed) = &*completion;
    let mut slot = result_slot
        .lock()
        .map_err(|_| LlmError::InvalidResponse("compact completion lock poisoned".to_owned()))?;
    while slot.result.is_none() && !slot.canceled {
        slot = changed.wait(slot).map_err(|_| {
            LlmError::InvalidResponse("compact completion lock poisoned".to_owned())
        })?;
    }
    let canceled = slot.canceled || abort.is_aborted();
    drop(slot);
    *private_trace = worker.join().map_err(|_| {
        LlmError::InvalidResponse("compact HTTP worker did not stop cleanly".to_owned())
    })?;
    let mut slot = result_slot
        .lock()
        .map_err(|_| LlmError::InvalidResponse("compact completion lock poisoned".to_owned()))?;
    if canceled {
        return Err(LlmError::Canceled);
    }
    let response_body = slot
        .result
        .take()
        .expect("compact completion is present unless canceled")?;
    let decode_started = private_trace::started(private_trace);
    let parsed = parse_compact_response(&response_body);
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), decode_started) {
        trace.decoded(started, parsed.is_ok());
    }
    parsed
}

fn register_compact_abort_waker(
    abort: &mut impl TurnAbort,
    completion: &std::sync::Arc<(std::sync::Mutex<CompactCompletion>, std::sync::Condvar)>,
    cancel_notify: &std::sync::Arc<tokio::sync::Notify>,
) -> Result<Box<dyn crate::TurnAbortWaker>, LlmError> {
    let wake_completion = path_std_sync::Arc::clone(completion);
    let wake_network = path_std_sync::Arc::clone(cancel_notify);
    let guard = abort.register_waker(path_std_sync::Arc::new(move || {
        if let Ok(mut state) = wake_completion.0.lock() {
            state.canceled = true;
            wake_completion.1.notify_all();
        }
        wake_network.notify_one();
    }));
    if abort.is_aborted() {
        return Err(LlmError::Canceled);
    }
    Ok(guard)
}

fn compact_http_request(
    config: &ResponsesConfig,
    thread_id: &str,
    body_str: &str,
    network: &tau_provider::OutboundNetworkPolicy,
    cancel_notify: &tokio::sync::Notify,
    failure_capture: &compact_failure_capture::CompactFailureCaptureContext,
    private_trace: &mut Option<private_trace::AttemptTrace>,
) -> Result<String, LlmError> {
    let url = compact_url(&config.base_url);
    let runtime = path_tokio_runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(LlmError::Io)?;
    runtime.block_on(async {
        let client = network.client_for(&url).map_err(LlmError::Outbound)?;
        let mut req = client
            .post(compact_url(&config.base_url))
            .timeout(DEFAULT_PROVIDER_STREAM_IDLE_TIMEOUT * 4)
            .header("content-type", "application/json")
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {}", config.api_key))
            .header("OpenAI-Beta", "responses=experimental")
            .header("session-id", thread_id)
            .header("thread-id", thread_id);
        if let Some(account_id) = &config.account_id {
            req = req.header("chatgpt-account-id", account_id);
        }
        if config.mode.is_lite_compatibility() {
            req = req.header(RESPONSES_LITE_HEADER, "true");
        }
        let response = tokio::select! {
            biased;
            () = cancel_notify.notified() => return Err(LlmError::Canceled),
            result = async {
                if let Some(trace) = private_trace.as_mut() {
                    trace.record_dispatch();
                }
                req.body(body_str.to_owned()).send().await
            } => result.map_err(|error| {
                LlmError::Outbound(network.reqwest_error(
                    &url,
                    tau_provider::OutboundPhase::Request,
                    &error,
                ))
            })?,
        };
        if !response.status().is_success() {
            let code = response.status().as_u16();
            let headers = response.headers().clone();
            if let Some(error) = network.proxy_response_error(&url, code) {
                failure_capture.submit(
                    code,
                    &headers,
                    failure_capture.body_capture().finish(false),
                );
                return Err(LlmError::Outbound(error));
            }
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| {
                    tau_provider::retry_policy::parse_retry_after(value, SystemTime::now())
                });
            let body =
                read_compact_error_body(response, failure_capture, cancel_notify, private_trace)
                    .await?;
            return Err(match retry_after {
                Some(delay) => LlmError::HttpStatusRetryAfter(code, body, delay),
                None => LlmError::HttpStatus(code, body),
            });
        }
        tokio::select! {
            biased;
            () = cancel_notify.notified() => Err(LlmError::Canceled),
            result = read_compact_body(
                response,
                MAX_COMPACT_SUCCESS_BODY_BYTES,
                network,
                &url,
                private_trace,
            ) => result,
        }
    })
}

async fn read_compact_error_body(
    mut response: reqwest::Response,
    failure_capture: &compact_failure_capture::CompactFailureCaptureContext,
    cancel_notify: &tokio::sync::Notify,
    private_trace: &mut Option<private_trace::AttemptTrace>,
) -> Result<String, LlmError> {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let mut body = failure_capture.body_capture();
    let mut complete = false;
    let mut canceled = false;
    loop {
        let next = tokio::select! {
            biased;
            () = cancel_notify.notified() => {
                canceled = true;
                break;
            }
            result = response.chunk() => result,
        };
        match next {
            Ok(Some(chunk)) => {
                if let Some(trace) = private_trace.as_mut() {
                    trace.first_input(chunk.len());
                }
                body.push(&chunk);
                #[cfg(test)]
                failure_capture.observe_test_body_chunk();
                if body.reached_retention_limit() {
                    break;
                }
            }
            Ok(None) => {
                complete = true;
                break;
            }
            Err(_) => break,
        }
    }
    let body = body.finish(complete);
    let provider_error_text = body.provider_error_text();
    failure_capture.submit(status, &headers, body);
    if canceled {
        Err(LlmError::Canceled)
    } else {
        Ok(provider_error_text)
    }
}

async fn read_compact_body(
    mut response: reqwest::Response,
    limit: usize,
    network: &tau_provider::OutboundNetworkPolicy,
    url: &str,
    private_trace: &mut Option<private_trace::AttemptTrace>,
) -> Result<String, LlmError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        LlmError::Outbound(network.reqwest_error(url, tau_provider::OutboundPhase::Body, &error))
    })? {
        if let Some(trace) = private_trace.as_mut() {
            trace.first_input(chunk.len());
        }
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(LlmError::InvalidResponse(
                "compact response exceeded size limit".to_owned(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes)
        .map_err(|_| LlmError::InvalidResponse("compact response was not UTF-8".to_owned()))
}

fn parse_compact_response(response_body: &str) -> Result<Vec<ContextItem>, LlmError> {
    #[derive(Deserialize)]
    struct CompactResponse<'a> {
        #[serde(borrow)]
        output: Vec<&'a RawValue>,
    }
    let response: CompactResponse<'_> =
        serde_json::from_str(response_body).map_err(LlmError::Json)?;
    let mut state = StreamState::new();
    for (index, item) in response.output.iter().enumerate() {
        let event = format!(
            r#"{{"type":"response.output_item.done","output_index":{index},"item":{}}}"#,
            item.get()
        );
        apply_raw_json_event(&mut state, &event, &mut |_| {})?;
    }
    let output = state.into_output_items();
    tau_proto::ValidatedCompactionWindow::new(output)
        .map(tau_proto::ValidatedCompactionWindow::into_items)
        .map_err(|error| LlmError::InvalidResponse(error.to_owned()))
}

pub(super) fn stream_idle_timeout_error(
    transport: tau_proto::ProviderBackendTransport,
    agent_prompt_id: &str,
    turn_started_at: Instant,
    last_event_at: Instant,
    idle_timeout: Duration,
    state: &StreamState,
    source: Option<std::io::Error>,
) -> LlmError {
    let now = Instant::now();
    let source = source
        .map(|error| format!(" source={}", error.kind()))
        .unwrap_or_default();
    LlmError::HttpStatus(
        0,
        format!(
            "stream error: provider stream idle timeout: transport={transport:?} agent_prompt_id={agent_prompt_id} elapsed={:.3}s idle={:.3}s idle_timeout={:.3}s partial_output={}{source}",
            now.saturating_duration_since(turn_started_at).as_secs_f64(),
            now.saturating_duration_since(last_event_at).as_secs_f64(),
            idle_timeout.as_secs_f64(),
            stream_has_partial_output(state),
        ),
    )
}

fn stream_ended_without_terminal_error(
    transport: tau_proto::ProviderBackendTransport,
    agent_prompt_id: &str,
    turn_started_at: Instant,
    last_event_at: Instant,
    state: &StreamState,
) -> LlmError {
    let now = Instant::now();
    LlmError::HttpStatus(
        0,
        format!(
            "stream error: provider stream ended without terminal event: transport={transport:?} agent_prompt_id={agent_prompt_id} elapsed={:.3}s idle={:.3}s partial_output={}",
            now.saturating_duration_since(turn_started_at).as_secs_f64(),
            now.saturating_duration_since(last_event_at).as_secs_f64(),
            stream_has_partial_output(state),
        ),
    )
}

fn stream_has_partial_output(state: &StreamState) -> bool {
    state.assistant_text_bytes() != 0
        || state.has_reasoning_summary()
        || !state.output_items.is_empty()
        || state.response_id.is_some()
        || state.input_tokens.is_some()
        || state.cached_tokens.is_some()
        || state.output_tokens.is_some()
}

pub(super) fn replay_unconsumed_frames_error(
    transport: tau_proto::ProviderBackendTransport,
    remaining: usize,
) -> LlmError {
    LlmError::HttpStatus(
        0,
        format!(
            "stream error: provider replay has unconsumed frames: transport={transport:?} remaining={remaining}"
        ),
    )
}

fn load_vcr_config() -> Result<Option<tau_vcr::VcrConfig>, LlmError> {
    Ok(tau_vcr::VcrConfig::from_env())
}

/// Loads a provider cassette whose request exactly matches any supplied
/// candidate.
pub(super) fn load_provider_stream_cassette_candidates(
    vcr_config: &tau_vcr::VcrConfig,
    request: &PromptPayload<'_>,
    agent_prompt_id: &str,
    transport: tau_proto::ProviderBackendTransport,
    request_bodies: &[serde_json::Value],
) -> Result<Option<ProviderStreamCassette>, LlmError> {
    let store = vcr_config.store();
    let key = provider_vcr_key(request, agent_prompt_id, transport);
    let cassette = store
        .get::<ProviderStreamCassette>(&key)
        .map_err(LlmError::Vcr)?;
    match (vcr_config.mode, cassette) {
        (tau_vcr::VcrMode::Off, _) => Ok(None),
        (tau_vcr::VcrMode::ReplayOnly, None) => {
            Err(LlmError::Vcr(tau_vcr::VcrError::Missing { key }))
        }
        (tau_vcr::VcrMode::ReplayOnly | tau_vcr::VcrMode::RecordIfMissing, Some(cassette)) => {
            validate_provider_stream_cassette_candidates(&key, &cassette, request_bodies)?;
            Ok(Some(cassette))
        }
        (tau_vcr::VcrMode::RecordIfMissing, None) => Ok(None),
    }
}

pub(super) fn provider_vcr_key(
    request: &PromptPayload<'_>,
    agent_prompt_id: &str,
    transport: tau_proto::ProviderBackendTransport,
) -> String {
    format!(
        "{}-{}-{}",
        request.session_id.as_str(),
        agent_prompt_id,
        provider_backend_transport_label(transport)
    )
}

fn validate_provider_stream_cassette_candidates(
    key: &str,
    cassette: &ProviderStreamCassette,
    request_bodies: &[serde_json::Value],
) -> Result<(), LlmError> {
    if cassette.version != PROVIDER_STREAM_CASSETTE_VERSION {
        return Err(LlmError::Vcr(tau_vcr::VcrError::UnsupportedVersion {
            key: key.to_owned(),
            version: cassette.version,
        }));
    }
    if !request_bodies.contains(&cassette.request) {
        let request_body = request_bodies
            .first()
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        return Err(LlmError::Vcr(tau_vcr::request_mismatch(
            key,
            &cassette.request,
            &request_body,
        )));
    }
    validate_provider_stream_resources(key, &cassette.stream)?;
    Ok(())
}

fn validate_provider_stream_resources(
    key: &str,
    stream: &ProviderRawEventStream,
) -> Result<(), LlmError> {
    if stream.raw_events.is_empty() {
        return Err(invalid_provider_cassette(key, "stream is empty"));
    }
    if stream.raw_events.len() > MAX_PROVIDER_CASSETTE_EVENTS {
        return Err(invalid_provider_cassette(key, "too many stream events"));
    }
    for event in &stream.raw_events {
        if event.raw.len() > MAX_PROVIDER_CASSETTE_FRAME_BYTES {
            return Err(invalid_provider_cassette(key, "stream frame is too large"));
        }
        if event.delta_micros > MAX_PROVIDER_CASSETTE_DELTA_MICROS {
            return Err(invalid_provider_cassette(
                key,
                "stream event delta exceeds the replay limit",
            ));
        }
    }
    if stream
        .raw_events
        .iter()
        .map(|event| event.raw.len())
        .sum::<usize>()
        > MAX_PROVIDER_CASSETTE_RAW_BYTES
    {
        return Err(invalid_provider_cassette(
            key,
            "aggregate stream frames are too large",
        ));
    }
    Ok(())
}

fn invalid_provider_cassette(key: &str, reason: &str) -> LlmError {
    LlmError::Vcr(tau_vcr::VcrError::InvalidCassette {
        key: key.to_owned(),
        reason: reason.to_owned(),
    })
}

fn provider_backend_transport_label(
    transport: tau_proto::ProviderBackendTransport,
) -> &'static str {
    match transport {
        tau_proto::ProviderBackendTransport::HttpSse => "http-sse",
        tau_proto::ProviderBackendTransport::Websocket => "websocket",
    }
}

/// Applies one decoded `response.*` event in tests.
///
/// The helper re-encodes the test value before using the production raw-event
/// path. Production callers must retain the provider bytes directly.
#[cfg(test)]
pub fn apply_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<bool, LlmError> {
    let raw = serde_json::to_string(event).map_err(LlmError::Json)?;
    apply_raw_json_event(state, &raw, on_update)
}

/// Applies one raw upstream Responses event while preserving replay sidecars.
///
/// Returns `Ok(true)` when the event terminates the stream
/// (`response.completed` / `response.done`), `Ok(false)` to keep reading, or an
/// error when the server signaled a model-side failure or an indexed event
/// failed local validation or slot-capacity reservation.
pub(super) fn apply_raw_json_event(
    state: &mut StreamState,
    data: &str,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<bool, LlmError> {
    let decoded = match DecodedEvent::decode(data) {
        Ok(decoded) => decoded,
        Err(_) => return Ok(false),
    };
    apply_parsed_json_event(state, decoded.value(), decoded.raw_item(), on_update)
}

/// Applies one already-decoded event while preserving its raw item sidecar.
pub(super) fn apply_parsed_json_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    raw_item_json: Option<&str>,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<bool, LlmError> {
    apply_parsed_json_event_observed(state, event, raw_item_json, on_update)
        .map(|application| application.terminal)
}

/// Closed parser disposition for one successfully accepted Responses event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ParsedEventDisposition {
    /// The event mutated or completed semantic response state.
    Semantic,
    /// The event was recognized lifecycle metadata.
    Recognized,
    /// The compatibility parser intentionally ignored the event.
    Unknown,
}

/// Accepted parser result with both terminal and diagnostic disposition.
pub(super) struct ParsedEventApplication {
    /// Whether this event completed the response stream.
    pub(super) terminal: bool,
    /// Closed parser-owned event disposition.
    pub(super) disposition: ParsedEventDisposition,
}

/// Applies one event and returns the parser-owned accepted disposition.
pub(super) fn apply_parsed_json_event_observed(
    state: &mut StreamState,
    event: &serde_json::Value,
    raw_item_json: Option<&str>,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<ParsedEventApplication, LlmError> {
    let event_type = event["type"].as_str().unwrap_or("");
    state.unknown.fields(
        "codex.event",
        event,
        &[
            "type",
            "sequence_number",
            "response",
            "item",
            "output_index",
            "item_id",
            "content_index",
            "summary_index",
            "delta",
            "text",
            "arguments",
            "input",
            "part",
            "error",
            "code",
            "message",
            "param",
        ],
    );
    state.unknown.fields(
        "codex.response",
        &event["response"],
        &[
            "id",
            "object",
            "created_at",
            "status",
            "error",
            "incomplete_details",
            "instructions",
            "max_output_tokens",
            "model",
            "output",
            "parallel_tool_calls",
            "previous_response_id",
            "reasoning",
            "store",
            "temperature",
            "text",
            "tool_choice",
            "tools",
            "top_p",
            "truncation",
            "usage",
            "user",
            "metadata",
            "service_tier",
            "background",
            "max_tool_calls",
            "prompt_cache_key",
            "end_turn",
        ],
    );

    let stream_update_applied =
        apply_stream_update_event(state, event, raw_item_json, event_type, on_update)?;
    if stream_update_applied {
        return Ok(ParsedEventApplication {
            terminal: false,
            disposition: ParsedEventDisposition::Semantic,
        });
    }

    match event_type {
        "response.completed" | "response.done" => {
            apply_terminal_event(state, event);
            Ok(ParsedEventApplication {
                terminal: true,
                disposition: ParsedEventDisposition::Recognized,
            })
        }
        "response.incomplete" => Err(response_incomplete_error(
            event,
            state.provider_evidence_mode,
        )),
        "response.failed" => Err(response_failed_error(event, state.provider_evidence_mode)),
        "error" => Err(stream_error_event(event, state.provider_evidence_mode)),
        "response.created" | "response.in_progress" => Ok(ParsedEventApplication {
            terminal: false,
            disposition: ParsedEventDisposition::Recognized,
        }),
        _ => {
            state.unknown.observe("codex.event_type", Some(event_type));
            Ok(ParsedEventApplication {
                terminal: false,
                disposition: ParsedEventDisposition::Unknown,
            })
        }
    }
}

/// Projects one parsed event's exact logical retained-state total without
/// cloning the full response accumulator or mutating live state.
pub(super) fn projected_retained_state_bytes(
    state: &StreamState,
    event: &serde_json::Value,
    raw_item_json: Option<&str>,
) -> Result<u64, LlmError> {
    let event_type = event["type"].as_str().unwrap_or("");
    if matches!(event_type, "response.completed" | "response.done") {
        let mut candidate = StreamState::new();
        candidate.provider_terminal_event = state.provider_terminal_event.clone();
        candidate.response_id = state.response_id.clone();
        let before = candidate.logical_retained_bytes();
        apply_terminal_event(&mut candidate, event);
        return Ok(state
            .admitted_retained_state_bytes()
            .saturating_sub(before)
            .saturating_add(candidate.logical_retained_bytes()));
    }
    let output_index = IndexedStreamUpdate::from_event_type(event_type)
        .map(|_| parse_output_index(event))
        .transpose()?;
    if let Some(output_index) = output_index {
        validate_output_growth(state, output_index)?;
    }
    if event_type == "response.reasoning_summary_text.delta" {
        return Ok(state
            .admitted_retained_state_bytes()
            .saturating_add(event["delta"].as_str().map_or(0, str::len) as u64));
    }
    if event_type == "response.reasoning_summary_part.added" {
        let added = output_index
            .and_then(|index| state.reasoning_summaries.get(&index))
            .map_or(0, |thinking| {
                usize::from(!thinking.is_empty() && !thinking.ends_with("\n\n")) * 2
            });
        return Ok(state
            .admitted_retained_state_bytes()
            .saturating_add(added as u64));
    }
    let Some(output_index) = output_index else {
        return Ok(state.admitted_retained_state_bytes());
    };
    if let Some(item) = event.get("item") {
        validate_completed_opaque_raw_json(
            item,
            event_type == "response.output_item.done",
            raw_item_json,
        )?;
    }
    if let Some(projected) = projected_text_or_tool_bytes(state, event, event_type, output_index) {
        return Ok(projected);
    }
    Ok(projected_output_item_bytes(
        state,
        event,
        raw_item_json,
        event_type == "response.output_item.done",
        output_index,
    ))
}

fn projected_text_or_tool_bytes(
    state: &StreamState,
    event: &serde_json::Value,
    event_type: &str,
    output_index: usize,
) -> Option<u64> {
    let old_item = state.output_items.get(output_index);
    let old_payload = old_item.map_or(0, output_item_retained_payload_bytes);
    let slot_growth = output_index
        .saturating_add(1)
        .saturating_sub(state.output_items.len())
        .saturating_mul(std::mem::size_of::<OutputItemAccumulator>()) as u64;
    let old_message_len = match old_item {
        Some(OutputItemAccumulator::Message(message)) => message.text.len(),
        _ => 0,
    };
    let new_message_len = match event_type {
        "response.output_text.delta" => {
            old_message_len.checked_add(event["delta"].as_str()?.len())?
        }
        "response.output_text.done" => event["text"].as_str()?.len(),
        _ => 0,
    };
    if matches!(
        event_type,
        "response.output_text.delta" | "response.output_text.done"
    ) {
        let retained_non_text_payload = match old_item {
            Some(OutputItemAccumulator::Message(_)) => {
                old_payload.saturating_sub(u64::try_from(old_message_len).unwrap_or(u64::MAX))
            }
            _ => 0,
        };
        let new_payload = retained_non_text_payload
            .saturating_add(u64::try_from(new_message_len).unwrap_or(u64::MAX));
        return Some(
            state
                .admitted_retained_state_bytes()
                .saturating_sub(old_payload)
                .saturating_sub(old_message_len as u64)
                .saturating_add(new_payload)
                .saturating_add(new_message_len as u64)
                .saturating_add(slot_growth),
        );
    }

    let input = match event_type {
        "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
            event["delta"].as_str()?
        }
        "response.function_call_arguments.done" => event["arguments"].as_str()?,
        "response.custom_tool_call_input.done" => event["input"].as_str()?,
        _ => return None,
    };
    let (old_arguments_len, retained_non_argument_payload) = match old_item {
        Some(OutputItemAccumulator::ToolCall(call)) => {
            let old_arguments_len = call.arguments_json.len() as u64;
            (
                old_arguments_len,
                old_payload.saturating_sub(old_arguments_len),
            )
        }
        _ => {
            let empty_envelope = serde_json::to_vec(&ResponsesToolCallEnvelope::default())
                .ok()?
                .len() as u64;
            (0, empty_envelope)
        }
    };
    let new_arguments_len = if event_type.ends_with(".delta") {
        old_arguments_len.checked_add(input.len() as u64)?
    } else {
        input.len() as u64
    };
    Some(
        state
            .admitted_retained_state_bytes()
            .saturating_sub(old_payload)
            .saturating_sub(old_message_len as u64)
            .saturating_add(retained_non_argument_payload)
            .saturating_add(new_arguments_len)
            .saturating_add(slot_growth),
    )
}

fn projected_output_item_bytes(
    state: &StreamState,
    event: &serde_json::Value,
    raw_item_json: Option<&str>,
    done: bool,
    output_index: usize,
) -> u64 {
    let Some(item) = event.get("item") else {
        return state.admitted_retained_state_bytes();
    };
    let old_item = state.output_items.get(output_index);
    let old_payload = old_item.map_or(0, output_item_retained_payload_bytes);
    let old_message_len = match old_item {
        Some(OutputItemAccumulator::Message(message)) => message.text.len() as u64,
        _ => 0,
    };
    let mut materializes = true;
    let (new_payload, new_message_len) = match item["type"].as_str().unwrap_or("") {
        "function_call" | "custom_tool_call" => {
            let old_call = match old_item {
                Some(OutputItemAccumulator::ToolCall(call)) => Some(call),
                _ => None,
            };
            let id_len = item["call_id"]
                .as_str()
                .map_or_else(|| old_call.map_or(0, |call| call.id.len()), str::len);
            let name_len = item["name"]
                .as_str()
                .map_or_else(|| old_call.map_or(0, |call| call.name.len()), str::len);
            let old_arguments_len = old_call.map_or(0, |call| call.arguments_json.len());
            let final_input = match item["type"].as_str() {
                Some("function_call") => item["arguments"].as_str(),
                _ => item["input"].as_str(),
            };
            let arguments_len = if old_arguments_len == 0 {
                final_input.map_or(0, str::len)
            } else {
                old_arguments_len
            };
            let envelope_len = serde_json::to_vec(&responses_tool_call_envelope(item))
                .map_or(u64::MAX, |value| {
                    u64::try_from(value.len()).unwrap_or(u64::MAX)
                });
            (
                (id_len as u64)
                    .saturating_add(name_len as u64)
                    .saturating_add(arguments_len as u64)
                    .saturating_add(envelope_len),
                0,
            )
        }
        "message" if done && replay_only_message(item, old_item) => {
            (opaque_item_retained_bytes(item, raw_item_json), 0)
        }
        "message" if is_responses_assistant_message(item) => {
            let old_message = match old_item {
                Some(OutputItemAccumulator::Message(message)) => Some(message),
                _ => None,
            };
            if old_message.is_none() && !done && parse_phase_from_item(item).is_none() {
                materializes = false;
            }
            let text_len = if done {
                message_text_from_output_item(item).map_or_else(
                    || old_message.map_or(0, |message| message.text.len()),
                    |text| text.len(),
                )
            } else {
                old_message.map_or(0, |message| message.text.len())
            };
            let raw_len = if done {
                raw_item_json.map_or(0, str::len)
            } else {
                old_message
                    .and_then(|message| message.responses_raw_json.as_ref())
                    .map_or(0, String::len)
            };
            let citation_len = if done {
                citation_retained_payload_bytes(&citations_from_message_item(item))
            } else {
                old_message.map_or(0, |message| {
                    citation_retained_payload_bytes(&message.citations)
                })
            };
            (
                (text_len.saturating_add(raw_len) as u64).saturating_add(citation_len),
                text_len as u64,
            )
        }
        "message" => {
            materializes = false;
            (old_payload, old_message_len)
        }
        "reasoning" if done && item["encrypted_content"].is_string() => {
            (opaque_item_retained_bytes(item, raw_item_json), 0)
        }
        "reasoning" => {
            materializes = false;
            (old_payload, old_message_len)
        }
        "compaction" if done => (opaque_item_retained_bytes(item, raw_item_json), 0),
        "compaction" => {
            let retained = match old_item {
                Some(OutputItemAccumulator::Compaction(_)) => old_payload,
                _ => 0,
            };
            (retained, 0)
        }
        "" => {
            materializes = false;
            (old_payload, old_message_len)
        }
        _ if done => (opaque_item_retained_bytes(item, raw_item_json), 0),
        _ => (old_payload, old_message_len),
    };
    if !materializes {
        return state.admitted_retained_state_bytes();
    }
    let slot_growth = output_index
        .saturating_add(1)
        .saturating_sub(state.output_items.len())
        .saturating_mul(std::mem::size_of::<OutputItemAccumulator>()) as u64;
    state
        .admitted_retained_state_bytes()
        .saturating_sub(old_payload)
        .saturating_sub(old_message_len)
        .saturating_add(new_payload)
        .saturating_add(new_message_len)
        .saturating_add(slot_growth)
}

fn opaque_item_retained_bytes(item: &serde_json::Value, raw_item_json: Option<&str>) -> u64 {
    let semantic_len = serde_json::to_vec(&json_to_cbor(item)).map_or(u64::MAX, |value| {
        u64::try_from(value.len()).unwrap_or(u64::MAX)
    });
    let raw_len = raw_item_json
        .expect("completed opaque item raw JSON validated before projection")
        .len();
    semantic_len.saturating_add(raw_len as u64)
}

fn validate_output_growth(state: &StreamState, output_index: usize) -> Result<(), LlmError> {
    let needed_len = output_index
        .checked_add(1)
        .ok_or_else(invalid_output_index)?;
    let growth = needed_len.saturating_sub(state.output_items.len());
    if MAX_OUTPUT_SLOT_GROWTH < growth {
        return Err(invalid_output_index());
    }
    Ok(())
}

fn apply_stream_update_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    raw_item_json: Option<&str>,
    event_type: &str,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<bool, LlmError> {
    let Some(update) = IndexedStreamUpdate::from_event_type(event_type) else {
        return Ok(false);
    };
    let output_index = prepare_output_index(state, event)?;
    match update {
        IndexedStreamUpdate::OutputTextDelta => {
            apply_output_text_delta_event(state, event, output_index, on_update)?;
        }
        IndexedStreamUpdate::OutputTextDone => {
            apply_output_text_done_event(state, event, output_index, on_update)?;
        }
        IndexedStreamUpdate::ReasoningSummaryTextDelta => {
            apply_reasoning_summary_delta_event(state, event, output_index, on_update)?;
        }
        IndexedStreamUpdate::ReasoningSummaryPartAdded => {
            apply_reasoning_summary_part_added(state, output_index);
        }
        IndexedStreamUpdate::FunctionCallArgumentsDelta => {
            apply_tool_delta_event(
                state,
                event,
                output_index,
                tau_proto::ToolType::Function,
                on_update,
            )?;
        }
        IndexedStreamUpdate::FunctionCallArgumentsDone => apply_tool_done_event(
            state,
            event,
            output_index,
            tau_proto::ToolType::Function,
            ToolInputField::Arguments,
            on_update,
        )?,
        IndexedStreamUpdate::CustomToolCallInputDelta => {
            apply_tool_delta_event(
                state,
                event,
                output_index,
                tau_proto::ToolType::Custom,
                on_update,
            )?;
        }
        IndexedStreamUpdate::CustomToolCallInputDone => apply_tool_done_event(
            state,
            event,
            output_index,
            tau_proto::ToolType::Custom,
            ToolInputField::Input,
            on_update,
        )?,
        IndexedStreamUpdate::OutputItemAdded => {
            apply_output_item_event(
                state,
                event,
                output_index,
                raw_item_json,
                OutputItemEventKind::Added,
                on_update,
            )?;
        }
        IndexedStreamUpdate::OutputItemDone => {
            apply_output_item_event(
                state,
                event,
                output_index,
                raw_item_json,
                OutputItemEventKind::Done,
                on_update,
            )?;
        }
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IndexedStreamUpdate {
    OutputTextDelta,
    OutputTextDone,
    ReasoningSummaryTextDelta,
    ReasoningSummaryPartAdded,
    FunctionCallArgumentsDelta,
    FunctionCallArgumentsDone,
    CustomToolCallInputDelta,
    CustomToolCallInputDone,
    OutputItemAdded,
    OutputItemDone,
}

impl IndexedStreamUpdate {
    fn from_event_type(event_type: &str) -> Option<Self> {
        match event_type {
            "response.output_text.delta" => Some(Self::OutputTextDelta),
            "response.output_text.done" => Some(Self::OutputTextDone),
            "response.reasoning_summary_text.delta" => Some(Self::ReasoningSummaryTextDelta),
            "response.reasoning_summary_part.added" => Some(Self::ReasoningSummaryPartAdded),
            "response.function_call_arguments.delta" => Some(Self::FunctionCallArgumentsDelta),
            "response.function_call_arguments.done" => Some(Self::FunctionCallArgumentsDone),
            "response.custom_tool_call_input.delta" => Some(Self::CustomToolCallInputDelta),
            "response.custom_tool_call_input.done" => Some(Self::CustomToolCallInputDone),
            "response.output_item.added" => Some(Self::OutputItemAdded),
            "response.output_item.done" => Some(Self::OutputItemDone),
            _ => None,
        }
    }
}

/// Extracts an exact item sidecar through the previous test oracle.
#[cfg(test)]
fn raw_output_item_json(event_json: &str) -> Option<&str> {
    #[derive(Deserialize)]
    struct RawOutputItemEvent<'a> {
        #[serde(borrow)]
        item: Option<&'a RawValue>,
    }

    serde_json::from_str::<RawOutputItemEvent<'_>>(event_json)
        .ok()
        .and_then(|event| event.item.map(RawValue::get))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputItemEventKind {
    Added,
    Done,
}

impl OutputItemEventKind {
    fn is_done(self) -> bool {
        matches!(self, Self::Done)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToolInputField {
    Arguments,
    Input,
}

fn parse_output_index(event: &serde_json::Value) -> Result<usize, LlmError> {
    match event.get("output_index") {
        None => Ok(0),
        Some(output_index) => output_index
            .as_u64()
            .and_then(|output_index| usize::try_from(output_index).ok())
            .filter(|output_index| u32::try_from(*output_index).is_ok())
            .ok_or_else(invalid_output_index),
    }
}

fn prepare_output_index(
    state: &mut StreamState,
    event: &serde_json::Value,
) -> Result<usize, LlmError> {
    let output_index = parse_output_index(event)?;
    let needed_len = output_index
        .checked_add(1)
        .ok_or_else(invalid_output_index)?;
    let growth = needed_len.saturating_sub(state.output_items.len());
    if MAX_OUTPUT_SLOT_GROWTH < growth {
        return Err(invalid_output_index());
    }
    state
        .output_items
        .try_reserve(growth)
        .map_err(|_| invalid_output_index())?;
    Ok(output_index)
}

fn invalid_output_index() -> LlmError {
    LlmError::InvalidResponse(INVALID_OUTPUT_INDEX.to_owned())
}

fn apply_output_text_delta_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    output_index: usize,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<(), LlmError> {
    let Some(delta) = event["delta"].as_str() else {
        return Ok(());
    };
    state.check_message_delta(output_index, delta)?;
    state.append_message_delta_at(output_index, delta);
    on_update(state);
    Ok(())
}

fn apply_output_text_done_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    output_index: usize,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<(), LlmError> {
    let Some(text) = event["text"].as_str() else {
        return Ok(());
    };
    state.check_message_snapshot(output_index, text)?;
    state.set_message_text_at(output_index, text);
    on_update(state);
    Ok(())
}

fn apply_reasoning_summary_delta_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    output_index: usize,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<(), LlmError> {
    let Some(delta) = event["delta"].as_str() else {
        return Ok(());
    };
    state.check_reasoning_delta(output_index, delta)?;
    state.append_reasoning_summary_delta_at(output_index, delta);
    on_update(state);
    Ok(())
}

fn apply_reasoning_summary_part_added(state: &mut StreamState, output_index: usize) {
    // Each summary part is a separate paragraph. Insert a blank line between
    // parts so consecutive paragraphs are visually separated.
    state.start_reasoning_summary_part_at(output_index);
}

fn apply_tool_delta_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    output_index: usize,
    tool_type: tau_proto::ToolType,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<(), LlmError> {
    let Some(delta) = event["delta"].as_str() else {
        return Ok(());
    };
    check_tool_delta(state, output_index, tool_type, delta)?;
    state
        .tool_call_at_mut(output_index, tool_type)
        .arguments_json
        .push_str(delta);
    on_update(state);
    Ok(())
}

fn apply_tool_done_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    output_index: usize,
    tool_type: tau_proto::ToolType,
    input_field: ToolInputField,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<(), LlmError> {
    let Some(input) = tool_input_from_event(event, input_field) else {
        return Ok(());
    };
    check_tool_snapshot(state, output_index, tool_type, input)?;
    state
        .tool_call_at_mut(output_index, tool_type)
        .arguments_json = input.to_owned();
    on_update(state);
    Ok(())
}

fn tool_input_from_event(event: &serde_json::Value, input_field: ToolInputField) -> Option<&str> {
    match input_field {
        ToolInputField::Arguments => event["arguments"].as_str(),
        ToolInputField::Input => event["input"].as_str(),
    }
}

fn check_tool_delta(
    state: &mut StreamState,
    output_index: usize,
    tool_type: tau_proto::ToolType,
    delta: &str,
) -> Result<(), LlmError> {
    match tool_type {
        tau_proto::ToolType::Function => state.check_function_arguments_delta(output_index, delta),
        tau_proto::ToolType::Custom => state.check_custom_tool_input_delta(output_index, delta),
    }
}

fn check_tool_snapshot(
    state: &mut StreamState,
    output_index: usize,
    tool_type: tau_proto::ToolType,
    input: &str,
) -> Result<(), LlmError> {
    match tool_type {
        tau_proto::ToolType::Function => {
            state.check_function_arguments_snapshot(output_index, input)
        }
        tau_proto::ToolType::Custom => state.check_custom_tool_input_snapshot(output_index, input),
    }
}

fn apply_output_item_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    output_index: usize,
    raw_item_json: Option<&str>,
    kind: OutputItemEventKind,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<(), LlmError> {
    let Some(item) = event.get("item") else {
        return Ok(());
    };
    state.unknown.fields(
        "codex.item",
        item,
        &[
            "type",
            "id",
            "status",
            "role",
            "content",
            "phase",
            "call_id",
            "name",
            "arguments",
            "input",
            "summary",
            "encrypted_content",
            "action",
        ],
    );
    if let Some(parts) = item["content"].as_array() {
        for part in parts {
            if !matches!(part["type"].as_str(), Some("output_text" | "refusal")) {
                state
                    .unknown
                    .observe("codex.content_part", part["type"].as_str());
            }
        }
    }
    validate_completed_opaque_raw_json(item, kind.is_done(), raw_item_json)?;
    if kind.is_done() && item["type"].as_str() == Some("web_search_call") {
        state.hosted_action_guard.complete(item)?;
    }
    let mut changed = apply_output_item_tool(state, item, output_index, kind)?;
    changed |= apply_output_item_message(state, item, raw_item_json, output_index, kind)?;
    changed |= apply_output_item_reasoning(state, item, raw_item_json, output_index, kind);
    changed |= apply_output_item_compaction(state, item, raw_item_json, output_index, kind);
    changed |= apply_output_item_unknown(state, item, raw_item_json, output_index, kind);
    if changed {
        on_update(state);
    }
    Ok(())
}

fn validate_completed_opaque_raw_json(
    item: &serde_json::Value,
    completed: bool,
    raw_item_json: Option<&str>,
) -> Result<(), LlmError> {
    let item_type = item["type"].as_str();
    let retains_opaque = completed
        && (replay_only_message(item, None)
            || matches!(item_type, Some("compaction"))
            || matches!(item_type, Some("reasoning")) && item["encrypted_content"].is_string()
            || item_type.is_some_and(|item_type| !is_known_output_item_type(item_type)));
    if retains_opaque && raw_item_json.is_none() {
        return Err(LlmError::InvalidResponse(
            "completed opaque provider item omitted raw JSON".to_owned(),
        ));
    }
    Ok(())
}

fn apply_output_item_tool(
    state: &mut StreamState,
    item: &serde_json::Value,
    output_index: usize,
    kind: OutputItemEventKind,
) -> Result<bool, LlmError> {
    let Some(tool_type) = tool_type_from_output_item(item) else {
        return Ok(false);
    };
    if kind.is_done()
        && let Some(final_input) = final_tool_input(item, tool_type)
    {
        check_tool_snapshot(state, output_index, tool_type, final_input)?;
    }
    let mut call = state.tool_call_at_mut(output_index, tool_type);
    let mut changed = false;
    if let Some(id) = item["call_id"].as_str() {
        call.id = id.to_owned();
        changed = true;
    }
    if let Some(name) = item["name"].as_str() {
        call.name = name.to_owned();
        changed = true;
    }
    if call.arguments_json.is_empty()
        && let Some(final_input) = final_tool_input(item, tool_type)
    {
        call.arguments_json = final_input.to_owned();
        changed = true;
    }
    let responses_envelope = responses_tool_call_envelope(item);
    if call.responses_envelope != responses_envelope {
        call.responses_envelope = responses_envelope;
        changed = true;
    }
    drop(call);
    if kind.is_done()
        && let Some(OutputItemAccumulator::ToolCall(call)) = state.output_items.get(output_index)
    {
        state
            .hosted_action_guard
            .complete_local_tool(&call.id, &call.name);
    }
    Ok(changed)
}

fn responses_tool_call_envelope(item: &serde_json::Value) -> ResponsesToolCallEnvelope {
    let extra_fields = item.as_object().and_then(|object| {
        let extra: serde_json::Map<String, serde_json::Value> = object
            .iter()
            .filter(|(key, _)| !is_structured_responses_tool_call_field(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        (!extra.is_empty()).then(|| json_to_cbor(&serde_json::Value::Object(extra)))
    });
    ResponsesToolCallEnvelope {
        item_id: item["id"].as_str().map(str::to_owned),
        status: item["status"].as_str().map(str::to_owned),
        extra_fields,
    }
}

fn is_structured_responses_tool_call_field(key: &str) -> bool {
    matches!(
        key,
        "type" | "id" | "status" | "call_id" | "name" | "arguments" | "input"
    )
}

fn tool_type_from_output_item(item: &serde_json::Value) -> Option<tau_proto::ToolType> {
    match item["type"].as_str() {
        Some("function_call") => Some(tau_proto::ToolType::Function),
        Some("custom_tool_call") => Some(tau_proto::ToolType::Custom),
        _ => None,
    }
}

fn final_tool_input(item: &serde_json::Value, tool_type: tau_proto::ToolType) -> Option<&str> {
    match tool_type {
        tau_proto::ToolType::Function => item["arguments"].as_str(),
        tau_proto::ToolType::Custom => item["input"].as_str(),
    }
}

fn apply_output_item_message(
    state: &mut StreamState,
    item: &serde_json::Value,
    raw_item_json: Option<&str>,
    output_index: usize,
    kind: OutputItemEventKind,
) -> Result<bool, LlmError> {
    if item["type"].as_str() != Some("message") {
        return Ok(false);
    }
    if !is_responses_assistant_message(item) {
        return Ok(false);
    }
    if kind.is_done() && replay_only_message(item, state.output_items.get(output_index)) {
        let raw = raw_item_json.expect("completed opaque message validated");
        state.set_unknown_provider_item_at(output_index, item, raw.to_owned());
        return Ok(true);
    }
    let phase = parse_phase_from_item(item);
    if kind.is_done() || phase.is_some() {
        state.set_message_phase_at(output_index, phase);
    }
    if kind.is_done()
        && let Some(text) = message_text_from_output_item(item)
    {
        state.check_message_snapshot(output_index, &text)?;
        state.set_message_text_at(output_index, &text);
    }
    if kind.is_done() {
        state.set_message_responses_raw_json_at(output_index, raw_item_json);
        state.set_message_citations_at(output_index, citations_from_message_item(item));
    }
    Ok(true)
}

/// Skip opaque-only messages after summary validation. Leave invalid indices
/// to the ordinary parser so compatibility handling cannot mask rejection.
pub(crate) fn ignore_replay_only_summary_message(
    event: &serde_json::Value,
    state: &mut StreamState,
) -> bool {
    let Ok(index) = parse_output_index(event) else {
        return false;
    };
    let item = &event["item"];
    if validate_output_growth(state, index).is_err()
        || !replay_only_message(item, state.output_items.get(index))
    {
        return false;
    }
    for part in item["content"].as_array().into_iter().flatten() {
        if let Some(kind) = unfamiliar_message_part(part) {
            state.unknown.observe("codex.summary_part", Some(kind));
        }
    }
    state.clear_empty_message_at(index);
    true
}

fn unfamiliar_message_part(part: &serde_json::Value) -> Option<&str> {
    part["type"]
        .as_str()
        .filter(|kind| !matches!(*kind, "output_text" | "text"))
}

/// Keep unfamiliar content in history without inventing assistant text or
/// promoting an empty streaming stub to a completed output item.
fn replay_only_message(item: &serde_json::Value, old: Option<&OutputItemAccumulator>) -> bool {
    is_responses_assistant_message(item)
        && !matches!(old, Some(OutputItemAccumulator::Message(message)) if !message.text.is_empty())
        && item["content"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .any(|part| unfamiliar_message_part(part).is_some())
                && !parts
                    .iter()
                    .any(|part| is_responses_text_part(part) && part["text"] != "")
        })
}

/// Convert untrusted Responses citation annotations into bounded semantic
/// metadata over the concatenated Tau assistant text.
fn citations_from_message_item(item: &serde_json::Value) -> Vec<tau_proto::ContentPart> {
    const MAX_CITATIONS: usize = 32;

    let mut citations = Vec::new();
    let mut invalid_metadata = false;
    let mut scalar_prefix = 0_u32;
    for part in item
        .get("content")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(text) = responses_text_part_text(part) else {
            continue;
        };
        let scalar_len = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
        for annotation in part
            .get("annotations")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            if annotation.get("type").and_then(serde_json::Value::as_str) != Some("url_citation") {
                continue;
            }
            if citations.len() >= MAX_CITATIONS {
                invalid_metadata = true;
                continue;
            }
            let (Some(start), Some(end), Some(url), Some(title)) = (
                annotation
                    .get("start_index")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok()),
                annotation
                    .get("end_index")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok()),
                annotation.get("url").and_then(serde_json::Value::as_str),
                annotation.get("title").and_then(serde_json::Value::as_str),
            ) else {
                invalid_metadata = true;
                continue;
            };
            if end <= start || scalar_len < end {
                invalid_metadata = true;
                continue;
            }
            let Some(combined_start) = scalar_prefix.checked_add(start) else {
                invalid_metadata = true;
                continue;
            };
            let Some(combined_end) = scalar_prefix.checked_add(end) else {
                invalid_metadata = true;
                continue;
            };
            let Ok(citation) =
                tau_proto::UrlCitation::try_new(combined_start, combined_end, url, title)
            else {
                invalid_metadata = true;
                continue;
            };
            citations.push(tau_proto::ContentPart::UrlCitation { citation });
        }
        let Some(next_scalar_prefix) = scalar_prefix.checked_add(scalar_len) else {
            invalid_metadata = true;
            break;
        };
        scalar_prefix = next_scalar_prefix;
    }
    if invalid_metadata {
        citations.push(tau_proto::ContentPart::CitationMetadataInvalid);
    }
    citations
}

fn apply_output_item_reasoning(
    state: &mut StreamState,
    item: &serde_json::Value,
    raw_item_json: Option<&str>,
    output_index: usize,
    kind: OutputItemEventKind,
) -> bool {
    // Capture reasoning items only on `output_item.done`, not on `added` — the
    // `added` event arrives before any summary parts/encrypted content stream
    // in, so its payload is just a stub. `done` carries the full item (id +
    // encrypted_content + summary) the harness needs to replay verbatim on the
    // next turn.
    //
    // The whole item is stashed as opaque JSON so a future wire-format change
    // (extra fields, schema rev) round-trips without code changes — same
    // Pi-style blob the harness re-emits on full-transcript replay.
    //
    // An item without `encrypted_content` is unreplayable: the server stores
    // reasoning only for `store: true` requests, and Codex forces `store:
    // false`, so a bare `rs_…` id in a later turn's `input[]` triggers
    // `Item with id 'rs_…' not found` and an 8-attempt retry loop. Skip
    // those — losing reasoning continuity on this turn is better than
    // poisoning the chain.
    if kind.is_done()
        && item["type"].as_str() == Some("reasoning")
        && item["encrypted_content"].is_string()
    {
        let item_json = raw_item_json.expect("completed opaque item raw JSON checked above");
        state.set_reasoning_item_at(output_index, item, item_json.to_owned());
        return true;
    }
    false
}

fn apply_output_item_compaction(
    state: &mut StreamState,
    item: &serde_json::Value,
    raw_item_json: Option<&str>,
    output_index: usize,
    kind: OutputItemEventKind,
) -> bool {
    if item["type"].as_str() != Some("compaction") {
        return false;
    }
    match kind {
        OutputItemEventKind::Added => state.start_compaction_item_at(output_index),
        OutputItemEventKind::Done => {
            let item_json = raw_item_json.expect("completed opaque item raw JSON checked above");
            state.set_compaction_item_at(output_index, item, item_json.to_owned())
        }
    }
    true
}

fn apply_output_item_unknown(
    state: &mut StreamState,
    item: &serde_json::Value,
    raw_item_json: Option<&str>,
    output_index: usize,
    kind: OutputItemEventKind,
) -> bool {
    let Some(item_type) = item["type"].as_str() else {
        return false;
    };
    if is_known_output_item_type(item_type) {
        return false;
    }
    state.unknown.observe("codex.output_item", Some(item_type));
    let hosted_web_search = item_type == "web_search_call";
    let web_action = hosted_web_search
        .then(|| web_activity::display_action(&item["action"]))
        .flatten();
    let hosted_web_search_call_id = hosted_web_search.then(|| {
        item["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("web-search-{output_index}"))
    });
    match kind {
        OutputItemEventKind::Added => {
            state.reserve_output_item_at(output_index);
            if let Some(call_id) = hosted_web_search_call_id {
                state.set_web_search_active(output_index, call_id, true, web_action);
            }
        }
        OutputItemEventKind::Done => {
            let item_json = raw_item_json.expect("completed opaque item raw JSON checked above");
            state.set_unknown_provider_item_at(output_index, item, item_json.to_owned());
            if let Some(call_id) = hosted_web_search_call_id {
                state.set_web_search_active(output_index, call_id, false, web_action);
            }
        }
    }
    true
}

fn is_known_output_item_type(item_type: &str) -> bool {
    matches!(
        item_type,
        "function_call" | "custom_tool_call" | "message" | "reasoning" | "compaction"
    )
}

fn apply_terminal_event(state: &mut StreamState, event: &serde_json::Value) {
    state.end_turn = event["response"]["end_turn"].as_bool();
    state.provider_terminal_event = Some(event.clone());
    apply_terminal_accounting(state, event);
}

/// Extract only accounting; failed envelopes never set continuation or terminal
/// success state and never admit their output items.
fn response_failure_accounting(event: &serde_json::Value) -> crate::ResponseAccounting {
    let mut state = StreamState::new();
    apply_terminal_accounting(&mut state, event);
    crate::ResponseAccounting {
        usage: state.usage(),
        provider_response_id: state.response_id,
    }
}

fn apply_terminal_accounting(state: &mut StreamState, event: &serde_json::Value) {
    if state.input_tokens.is_none() {
        state.input_tokens = terminal_usage_u64(event, "input_tokens");
    }
    if state.cached_tokens.is_none() {
        state.cached_tokens = event
            .get("response")
            .and_then(|response| {
                response["usage"]["input_tokens_details"]["cached_tokens"].as_u64()
            })
            .or_else(|| event["usage"]["input_tokens_details"]["cached_tokens"].as_u64());
    }
    if state.cache_write_tokens.is_none() {
        state.cache_write_tokens = event
            .get("response")
            .and_then(|response| {
                response["usage"]["input_tokens_details"]["cache_write_tokens"].as_u64()
            })
            .or_else(|| event["usage"]["input_tokens_details"]["cache_write_tokens"].as_u64())
            .or_else(|| terminal_usage_u64(event, "cache_write_tokens"));
    }
    if state.output_tokens.is_none() {
        state.output_tokens = terminal_usage_u64(event, "output_tokens");
    }
    if state.response_id.is_none() {
        state.response_id = event
            .get("response")
            .and_then(|response| response["id"].as_str())
            .or_else(|| event["id"].as_str())
            .map(str::to_owned);
    }
}

fn terminal_usage_u64(event: &serde_json::Value, name: &str) -> Option<u64> {
    event
        .get("response")
        .and_then(|response| response["usage"][name].as_u64())
        .or_else(|| event["usage"][name].as_u64())
}

fn response_incomplete_error(
    event: &serde_json::Value,
    mode: crate::attempt_failure::ProviderEvidenceMode,
) -> LlmError {
    let reason = event
        .get("response")
        .and_then(|r| r["incomplete_details"]["reason"].as_str())
        .unwrap_or("unknown reason");
    let reason = bounded_remote_text(reason, 64);
    LlmError::ProviderFailure(
        tau_proto::ProviderFailureKind::RequestRejected,
        format!("response incomplete: {reason}"),
    )
    .observed_response(
        path_crate_attempt_failure::AttemptFailureEvidence::provider_with_mode(event, mode),
        Some(response_failure_accounting(event)),
    )
}

fn response_failed_error(
    event: &serde_json::Value,
    mode: crate::attempt_failure::ProviderEvidenceMode,
) -> LlmError {
    let error = event
        .get("response")
        .and_then(|response| response.get("error"));
    let detail = error
        .and_then(|error| {
            error["message"]
                .as_str()
                .or_else(|| error["code"].as_str())
                .or_else(|| error["type"].as_str())
        })
        .unwrap_or("unknown error");
    let code = CanonicalIdentifierFamily::from_provider_event(event).classified();
    let detail = bounded_remote_text(detail, 512);
    let code = code.map(|code| bounded_remote_text(code, 64));
    let body = code.as_deref().map_or_else(
        || format!("response failed: {detail}"),
        |code| format!("response failed: {detail} (type={code})"),
    );
    if code.as_deref() == Some("context_length_exceeded") {
        return LlmError::ProviderFailure(
            tau_proto::ProviderFailureKind::ContextWindowExceeded,
            body,
        )
        .observed_response(
            path_crate_attempt_failure::AttemptFailureEvidence::provider_with_mode(event, mode),
            Some(response_failure_accounting(event)),
        );
    }
    if let Some(reason) = event_request_rejection(event, code.as_deref()) {
        return LlmError::RequestRejected {
            reason: reason.with_display_message(&detail),
            detail: body,
        }
        .observed_response(
            path_crate_attempt_failure::AttemptFailureEvidence::provider_with_mode(event, mode),
            Some(response_failure_accounting(event)),
        );
    }
    LlmError::StreamError {
        body,
        code,
        retry_after: failed_response_retry_hint(event, SystemTime::now()),
    }
    .observed_response(
        path_crate_attempt_failure::AttemptFailureEvidence::provider_with_mode(event, mode),
        Some(response_failure_accounting(event)),
    )
}

/// Model absence is terminal only in upstream's documented status shapes.
/// Other recognized request rejections retain their existing event policy.
fn event_request_rejection(
    event: &serde_json::Value,
    code: Option<&str>,
) -> Option<RequestRejectionReason> {
    let reason = RequestRejectionReason::from_code(code)?;
    if reason == RequestRejectionReason::ModelNotFound
        && event
            .get("status")
            .is_some_and(|status| !matches!(status.as_u64(), Some(400 | 403 | 404)))
    {
        return None;
    }
    Some(reason)
}

/// Prefer validated nested HTTP retry advice to canonical structured reset
/// metadata. Unlike Codex, Tau deliberately does not derive delays from prose.
fn failed_response_retry_hint(event: &serde_json::Value, now: SystemTime) -> Option<Duration> {
    json_retry_after(&event["response"]["error"]["headers"], now)
        .or_else(|| canonical_event_reset_hint(event, now))
}

/// Validate retry advice from an already bounded provider event. Preserve the
/// existing first-valid-header policy, including case-insensitive duplicates.
fn json_retry_after(headers: &serde_json::Value, now: SystemTime) -> Option<Duration> {
    headers.as_object().and_then(|headers| {
        headers.iter().find_map(|(name, value)| {
            let name = path_reqwest_header::HeaderName::from_bytes(name.as_bytes()).ok()?;
            if name != path_reqwest_header::RETRY_AFTER {
                return None;
            }
            let value = match value {
                serde_json::Value::String(value) => value.clone(),
                serde_json::Value::Number(value) => value.to_string(),
                serde_json::Value::Bool(value) => value.to_string(),
                _ => return None,
            };
            let value = path_reqwest_header::HeaderValue::from_str(&value).ok()?;
            tau_provider::retry_policy::parse_retry_after(value.to_str().ok()?, now)
        })
    })
}

/// Nested HTTP advice wins over top-level advice and structured reset fields.
/// Invalid or absent advice falls through; provider-authored prose never does.
fn stream_error_retry_hint(event: &serde_json::Value, now: SystemTime) -> Option<Duration> {
    json_retry_after(&event["error"]["headers"], now)
        .or_else(|| json_retry_after(&event["headers"], now))
        .or_else(|| canonical_event_reset_hint(event, now))
}

fn stream_error_event(
    event: &serde_json::Value,
    mode: crate::attempt_failure::ProviderEvidenceMode,
) -> LlmError {
    let detail = event["error"]["message"]
        .as_str()
        .or_else(|| event["message"].as_str())
        .unwrap_or("unknown error");
    // Preserve the error code alongside the message so the outer scheduler can
    // select class-specific cadence without making unfamiliar codes terminal.
    //
    // The OpenAI Responses streaming `error` event uses `code` at the top level
    // (e.g. `code: "rate_limit_exceeded"`); some Codex variants nest an
    // `error.code` or older-style `error.type`. We check all three so an
    // upstream wording drift does not lose cadence classification. The
    // `(type=...)` suffix is a stable substring contract matched by
    // `LlmError::retry_decision` and
    // `pool::is_recoverable_ws_error`.
    let error_code = CanonicalIdentifierFamily::from_provider_event(event).classified();
    let detail = bounded_remote_text(detail, 512);
    let error_code = error_code.map(|code| bounded_remote_text(code, 64));
    let body = match error_code.as_deref() {
        Some(code) => format!("stream error: {detail} (type={code})"),
        None => format!("stream error: {detail}"),
    };
    if error_code.as_deref() == Some("context_length_exceeded") {
        return LlmError::ProviderFailure(
            tau_proto::ProviderFailureKind::ContextWindowExceeded,
            body,
        )
        .observed(
            path_crate_attempt_failure::AttemptFailureEvidence::provider_with_mode(event, mode),
        );
    }
    if let Some(reason) = event_request_rejection(event, error_code.as_deref()) {
        return LlmError::RequestRejected {
            reason: reason.with_display_message(&detail),
            detail: body,
        }
        .observed(
            path_crate_attempt_failure::AttemptFailureEvidence::provider_with_mode(event, mode),
        );
    }
    let reset_hint = stream_error_retry_hint(event, path_std_time::SystemTime::now());
    LlmError::StreamError {
        body,
        code: error_code,
        retry_after: reset_hint,
    }
    .observed(path_crate_attempt_failure::AttemptFailureEvidence::provider_with_mode(event, mode))
}

fn canonical_event_reset_hint(
    event: &serde_json::Value,
    now: std::time::SystemTime,
) -> Option<std::time::Duration> {
    [
        Some(event),
        event.get("error"),
        event
            .get("response")
            .and_then(|response| response.get("error")),
    ]
    .into_iter()
    .flatten()
    .find_map(|value| {
        let object = value.as_object()?;
        if let Some(seconds) = object
            .get("resets_in_seconds")
            .and_then(serde_json::Value::as_u64)
        {
            return Some(path_std_time::Duration::from_secs(seconds));
        }
        let reset_at = object.get("resets_at")?.as_u64()?;
        let now = now.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        Some(path_std_time::Duration::from_secs(
            reset_at.saturating_sub(now),
        ))
    })
}

fn bounded_remote_text(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

// ---------------------------------------------------------------------------
// Request building
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ResponsesRequest {
    /// Compatibility of the lowered controls, including Lite's in-input tools.
    #[serde(skip)]
    compact_shape: Option<blake3::Hash>,
    // Serde emits declaration order, including when flattened into
    // response.create. Keep routing fields ahead of potentially multi-megabyte
    // input so incremental gateways need not buffer the prompt
    // before routing.
    model: String,
    /// Optional upstream service tier (`fast` for Fast mode, `flex` for
    /// lower-priority service).
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'static str>,
    /// Per-request transport metadata used by Responses-over-WebSocket.
    #[serde(skip_serializing_if = "Option::is_none")]
    client_metadata: Option<ResponsesClientMetadata>,
    input: Vec<ResponsesInputItem>,
    /// Always `Some(false)` on the ChatGPT Codex Responses endpoint —
    /// it rejects `store: true` even when chaining (see `build_request`).
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
    /// Whether the provider may issue multiple tool calls concurrently.
    ///
    /// Responses Lite requires this to be explicitly false.
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningRequest>,
    /// GPT-5 `text.verbosity` knob. Only set when the provider
    /// advertises `supports_verbosity`; otherwise omitted so older
    /// endpoints don't trip on an unknown field.
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<TextRequest>,
    /// Optional opt-ins for richer response payloads. Currently only
    /// used to flip on `"reasoning.encrypted_content"`, which makes
    /// the model return an opaque per-`reasoning`-item blob the
    /// harness persists and replays on later turns. Omitted entirely
    /// when nothing's asked for so older endpoints don't trip on an
    /// unknown field.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    /// Optional server-side context management controls.
    #[serde(skip_serializing_if = "Option::is_none")]
    context_management: Option<Vec<ContextManagementRequest>>,
    /// Stateful-chain mode: points to the prior turn's `response.id`.
    /// When set, the upstream API carries reasoning context across
    /// turns and the request body only needs the *new* input
    /// (`messages[previous_response.message_index..]`). The win is a
    /// smaller request and faster TTFT — the server keeps the prior
    /// reasoning hot rather than re-deriving it from a replayed
    /// transcript. On Codex this works alongside `store: false`; on
    /// the public Responses API it requires `store: true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
}

/// Exact `/codex/responses/compact` request shape, kept separate from ordinary
/// inference so new inference fields cannot reach the compact endpoint.
#[derive(Serialize)]
struct CompactRequest {
    /// Selected upstream model.
    model: String,
    /// Optional compact instruction string.
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    /// Complete compact context and lowered tool declarations.
    input: Vec<serde_json::Value>,
    /// Optional valid upstream response-chain anchor.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
    /// Optional stable provider cache key.
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    /// Optional selected provider service tier.
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'static str>,
}

#[derive(Serialize)]
/// Per-request metadata interpreted by the Responses WebSocket transport.
struct ResponsesClientMetadata {
    /// Truthful caller identity used by the ChatGPT Responses router.
    originator: &'static str,
    /// Model and optional service-tier route selection.
    #[serde(rename = "x-codex-routing-hint")]
    routing_hint: String,
    /// String-valued routing marker that opts this request into Responses Lite.
    #[serde(rename = "ws_request_header_x_openai_internal_codex_responses_lite")]
    #[serde(skip_serializing_if = "Option::is_none")]
    responses_lite: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResponsesInputItem {
    /// Only typed tool output can participate in wire-size media omission.
    MediaOutput(serde_json::Value),
    Raw(Box<RawValue>),
    Json(serde_json::Value),
}

impl ResponsesInputItem {
    fn json(value: serde_json::Value) -> Self {
        Self::Json(value)
    }

    fn tool_output(value: serde_json::Value) -> Self {
        if value["output"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|part| media_omission_text(part).is_some()))
        {
            Self::MediaOutput(value)
        } else {
            Self::Json(value)
        }
    }

    fn raw_json(raw_json: &str) -> Option<Self> {
        RawValue::from_string(raw_json.to_owned())
            .ok()
            .map(Self::Raw)
    }
}

/// Identify the inline media that can be omitted from typed tool output.
fn media_omission_text(part: &serde_json::Value) -> Option<&'static str> {
    match part["type"].as_str()? {
        "input_image" => Some("[image omitted: provider request size limit exceeded]"),
        "input_audio" => Some("[audio omitted: provider request size limit exceeded]"),
        _ => None,
    }
}

#[derive(Serialize)]
struct ReasoningRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<ReasoningContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

#[derive(Serialize)]
enum ReasoningContext {
    /// Server removes thinking after every user message.
    #[allow(dead_code)]
    #[serde(rename = "current_turn")]
    CurrentTurn,
    /// Server never removes thinking. Gives more cache hits.
    #[serde(rename = "all_turns")]
    AllTurns,
}

#[derive(Serialize)]
struct TextRequest {
    /// `low`/`medium`/`high` — see
    /// <https://developers.openai.com/api/docs/guides/deployment-checklist#set-up-textverbosity>.
    verbosity: &'static str,
}

#[derive(Serialize)]
struct ContextManagementRequest {
    #[serde(rename = "type")]
    ty: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    compact_threshold: Option<tau_proto::TokenCount>,
}

/// One borrowed item in the canonical provider-visible context timeline.
#[derive(Clone, Copy)]
enum BorrowedContextItem<'a> {
    /// An ordinary item, including standalone replacement window members.
    Context(&'a ContextItem),
    /// An inline boundary from assistant output, serialized like any context
    /// item.
    InlineCompaction(&'a ContextItem),
    /// A tool-result block item viewed through its canonical context wrapper.
    ToolResult(&'a ToolResultItem),
}

impl BorrowedContextItem<'_> {
    fn assistant_output(item: &ContextItem) -> BorrowedContextItem<'_> {
        match item {
            ContextItem::Compaction(_) => BorrowedContextItem::InlineCompaction(item),
            _ => BorrowedContextItem::Context(item),
        }
    }

    /// Returns whether this item is a harness compaction trigger.
    fn is_compaction_trigger(self) -> bool {
        matches!(self, Self::Context(ContextItem::CompactionTrigger))
    }
}

impl Serialize for BorrowedContextItem<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        #[serde(tag = "type", content = "payload", rename_all = "snake_case")]
        enum ToolResultContextItemRef<'a> {
            /// A borrowed tool result with the canonical `ContextItem` wrapper.
            ToolResult(&'a ToolResultItem),
        }

        match self {
            Self::Context(item) | Self::InlineCompaction(item) => item.serialize(serializer),
            Self::ToolResult(item) => {
                ToolResultContextItemRef::ToolResult(item).serialize(serializer)
            }
        }
    }
}

/// Iterator over the items borrowed from one semantic context block.
#[derive(Clone)]
enum BorrowedBlockItems<'a> {
    /// User-input context items.
    Context(std::slice::Iter<'a, ContextItem>),
    /// Assistant output may contain inline compaction boundaries.
    Assistant(std::slice::Iter<'a, ContextItem>),
    /// Tool-result items that need a borrowed `ContextItem` view.
    ToolResults(std::slice::Iter<'a, ToolResultItem>),
}

impl<'a> Iterator for BorrowedBlockItems<'a> {
    type Item = BorrowedContextItem<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Context(items) => items.next().map(BorrowedContextItem::Context),
            Self::Assistant(items) => items.next().map(BorrowedContextItem::assistant_output),
            Self::ToolResults(items) => items.next().map(BorrowedContextItem::ToolResult),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Context(items) | Self::Assistant(items) => items.size_hint(),
            Self::ToolResults(items) => items.size_hint(),
        }
    }
}

impl DoubleEndedIterator for BorrowedBlockItems<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Context(items) => items.next_back().map(BorrowedContextItem::Context),
            Self::Assistant(items) => items.next_back().map(BorrowedContextItem::assistant_output),
            Self::ToolResults(items) => items.next_back().map(BorrowedContextItem::ToolResult),
        }
    }
}

impl ExactSizeIterator for BorrowedBlockItems<'_> {}

/// Iterates over a prompt context without cloning its canonical items.
fn borrowed_context_items<'a>(
    context: &'a tau_proto::PromptContext,
) -> impl Clone + DoubleEndedIterator<Item = BorrowedContextItem<'a>> {
    context.blocks.iter().flat_map(|block| match block {
        tau_proto::ContextBlock::UserInput(block) => {
            BorrowedBlockItems::Context(block.items.iter())
        }
        tau_proto::ContextBlock::AssistantResponse(block) => {
            BorrowedBlockItems::Assistant(block.output_items.iter())
        }
        tau_proto::ContextBlock::ToolResults(block) => {
            BorrowedBlockItems::ToolResults(block.items.iter())
        }
    })
}

/// Connection-local response id plus proof of the exact context it represents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CachedResponseAnchor {
    /// Present only on live ordinary chains with consistent controls.
    compact_shape: Option<blake3::Hash>,
    /// Provider response id valid on the socket that produced it.
    response_id: String,
    /// Digest of the length-framed durable prompt and ordered canonical
    /// history.
    represented_prefix_fingerprint: blake3::Hash,
    /// Provider-reported input tokens represented by this successful response.
    prompt_input_tokens: Option<u64>,
}

impl CachedResponseAnchor {
    /// Versioned domain for count- and length-framed CBOR item fingerprints.
    const FINGERPRINT_DOMAIN: &'static [u8] = b"tau-provider-codex:response-prefix:cbor:v2\0";

    /// Captures one response id and the exact canonical prefix represented by
    /// it.
    ///
    /// Encoding failure makes the response ineligible for chaining; callers
    /// keep serving the prompt by sending full context instead.
    fn new(
        system_prompt: &str,
        response_id: String,
        represented_prefix: &[ContextItem],
    ) -> Option<Self> {
        Self::new_with_input_tokens_from_items(
            system_prompt,
            response_id,
            represented_prefix.len(),
            represented_prefix.iter().map(BorrowedContextItem::Context),
            None,
        )
    }

    /// Captures an anchor and its provider-token input length.
    fn new_with_input_tokens(
        system_prompt: &str,
        response_id: String,
        represented_prefix: &[ContextItem],
        prompt_input_tokens: Option<u64>,
    ) -> Option<Self> {
        let mut anchor = Self::new(system_prompt, response_id, represented_prefix)?;
        anchor.prompt_input_tokens = prompt_input_tokens;
        Some(anchor)
    }

    /// Captures an anchor from borrowed canonical items without materializing
    /// another represented-prefix vector.
    fn new_with_input_tokens_from_items<'a>(
        system_prompt: &str,
        response_id: String,
        item_count: usize,
        represented_prefix: impl IntoIterator<Item = BorrowedContextItem<'a>>,
        prompt_input_tokens: Option<u64>,
    ) -> Option<Self> {
        Some(Self {
            response_id,
            compact_shape: None,
            represented_prefix_fingerprint: Self::fingerprint_items(
                system_prompt,
                item_count,
                represented_prefix,
            )?,
            prompt_input_tokens,
        })
    }

    /// Reconstructs the latest transcript-derived anchor for VCR matching.
    fn latest_from_context(request: &PromptPayload<'_>) -> Option<Self> {
        let context = request.context;
        let system_prompt = request.system_prompt;
        let item_count = borrowed_context_items(context).count();
        let mut prefix_len = item_count;
        for block in context.blocks.iter().rev() {
            match block {
                tau_proto::ContextBlock::AssistantResponse(response) => {
                    if let Some(response_id) = response.provider_response_id.clone() {
                        return Self::new_with_input_tokens_from_items(
                            system_prompt,
                            response_id,
                            prefix_len,
                            borrowed_context_items(context).take(prefix_len),
                            None,
                        );
                    }
                    prefix_len = prefix_len.saturating_sub(response.output_items.len());
                }
                tau_proto::ContextBlock::UserInput(block) => {
                    prefix_len = prefix_len.saturating_sub(block.items.len());
                }
                tau_proto::ContextBlock::ToolResults(block) => {
                    prefix_len = prefix_len.saturating_sub(block.items.len());
                }
            }
        }
        None
    }

    /// Checks an exact ordered prefix using type-preserving CBOR item encoding.
    fn matches(&self, system_prompt: &str, represented_prefix: &[ContextItem]) -> bool {
        Self::fingerprint_items(
            system_prompt,
            represented_prefix.len(),
            represented_prefix.iter().map(BorrowedContextItem::Context),
        )
        .is_some_and(|fingerprint| fingerprint == self.represented_prefix_fingerprint)
    }

    /// Digests a known number of borrowed items without collecting them.
    fn fingerprint_items<'a>(
        system_prompt: &str,
        item_count: usize,
        items: impl IntoIterator<Item = BorrowedContextItem<'a>>,
    ) -> Option<blake3::Hash> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(Self::FINGERPRINT_DOMAIN);
        hasher.update(&u64::try_from(system_prompt.len()).ok()?.to_le_bytes());
        hasher.update(system_prompt.as_bytes());
        hasher.update(&u64::try_from(item_count).ok()?.to_le_bytes());
        for item in items {
            #[cfg(test)]
            FINGERPRINT_ITEM_OBSERVER.with(|observer| {
                if let Some(observer) = observer.borrow_mut().as_mut() {
                    observer(item);
                }
            });
            let mut encoded_len = 0_u64;
            tau_proto::encode_message(
                ByteCountWriter {
                    encoded_len: &mut encoded_len,
                },
                &item,
            )
            .ok()?;
            hasher.update(&encoded_len.to_le_bytes());
            tau_proto::encode_message(&mut hasher, &item).ok()?;
        }
        Some(hasher.finalize())
    }
}

/// Allocation-free writer that counts encoded canonical bytes.
struct ByteCountWriter<'a> {
    /// Accumulated encoded byte length.
    encoded_len: &'a mut u64,
}

impl path_std_io::Write for ByteCountWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> path_std_io::Result<usize> {
        *self.encoded_len = self
            .encoded_len
            .checked_add(u64::try_from(bytes.len()).map_err(path_std_io::Error::other)?)
            .ok_or_else(|| path_std_io::Error::other("canonical item byte length overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> path_std_io::Result<()> {
        Ok(())
    }
}

/// Rejects unresolved typed payloads before image-consuming request, replay or
/// warm lowering. Text-only routes retain explicit omission without fetching.
fn require_resolved_images(
    config: &ResponsesConfig,
    context: &tau_proto::PromptContext,
) -> Result<(), LlmError> {
    if crate::supports_image_tool_results(&config.model_id) && context.has_image_references() {
        return Err(LlmError::ProviderFailure(
            tau_proto::ProviderFailureKind::RequestRejected,
            "prepared image references must be resolved before provider submission".to_owned(),
        ));
    }
    Ok(())
}

fn build_request(
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    cached_response_anchor: Option<&CachedResponseAnchor>,
) -> ResponsesRequest {
    // Stateful chaining is valid only when the current canonical prefix through
    // the cached response is exactly what that response represented upstream.
    // Async input may commit before an in-flight response even though the
    // response did not observe it, so response-id identity alone is
    // insufficient.
    let context_item_count = borrowed_context_items(request.context).count();
    // SPEC-provider-history-continuity: a suffix represents this exact
    // prefix, never an approximation of the provider's accepted history.
    let previous_response = cached_response_anchor.and_then(|anchor| {
        let mut next_item_index = context_item_count;
        for block in request.context.blocks.iter().rev() {
            match block {
                tau_proto::ContextBlock::AssistantResponse(response) => {
                    if response.provider_response_id.as_deref() == Some(anchor.response_id.as_str())
                    {
                        // workaround for server side bug:
                        // server incorrectly build history if previous response
                        // id from compaction
                        //
                        // we solve by sending entire request in this case.
                        //
                        // this is pretty cheap, only happens for request after
                        // that normal
                        // previous_response_id should continue
                        if response
                            .output_items
                            .iter()
                            .any(|x| matches!(x, ContextItem::Compaction(_)))
                        {
                            return None;
                        }
                        let matches = CachedResponseAnchor::fingerprint_items(
                            request.system_prompt,
                            next_item_index,
                            borrowed_context_items(request.context).take(next_item_index),
                        )
                        .is_some_and(|fingerprint| {
                            fingerprint == anchor.represented_prefix_fingerprint
                        });
                        if !matches {
                            return None;
                        }
                        return Some((anchor.response_id.as_str(), next_item_index));
                    }
                    next_item_index = next_item_index.saturating_sub(response.output_items.len());
                }
                tau_proto::ContextBlock::UserInput(block) => {
                    next_item_index = next_item_index.saturating_sub(block.items.len());
                }
                tau_proto::ContextBlock::ToolResults(block) => {
                    next_item_index = next_item_index.saturating_sub(block.items.len());
                }
            }
        }
        None
    });
    let (input_start, previous_response_id) = match previous_response {
        Some((id, next_item_index)) if next_item_index <= context_item_count => {
            (next_item_index, Some(id.to_owned()))
        }
        _ => (0, None),
    };

    let responses_lite = config.mode.is_lite_compatibility();
    let preserve_compaction_trigger = request.compaction.is_none()
        && borrowed_context_items(request.context)
            .skip(input_start)
            .last()
            .is_some_and(BorrowedContextItem::is_compaction_trigger);
    let mut input = build_input_items(
        config,
        borrowed_context_items(request.context).skip(input_start),
        responses_lite,
        preserve_compaction_trigger,
    );

    let mut tools: Vec<serde_json::Value> =
        request.tools.iter().map(convert_tool_definition).collect();
    if !responses_lite {
        tools.extend(
            request
                .hosted_tools
                .iter()
                .map(convert_hosted_tool_definition),
        );
    }

    let tool_choice = match (request.tool_choice, tools.is_empty()) {
        // Harness-forced no-tools-this-turn: explicit `none` works
        // whether or not tools are declared (and is the whole point
        // of this branch — tools stay declared so the cache prefix
        // matches, the model is just told not to call them).
        (tau_proto::ToolChoice::None, _) => Some("none".to_owned()),
        // Default: only mention `tool_choice` when there are actual
        // tools — emitting `"auto"` on an empty list bumps the
        // request body for no reason and some endpoints reject it.
        (tau_proto::ToolChoice::Auto, false) => Some("auto".to_owned()),
        (tau_proto::ToolChoice::Auto, true) => None,
    };
    // A chained response already represents this developer prefix. Replays,
    // including fresh standalone compact requests, must carry it in full.
    if previous_response_id.is_none() {
        let mut prefix = Vec::new();
        if responses_lite {
            prefix.push(ResponsesInputItem::json(serde_json::json!({
                "type": "additional_tools", "role": "developer", "tools": tools,
            })));
        }
        if !request.system_prompt.is_empty() {
            prefix.push(ResponsesInputItem::json(serde_json::json!({
                "type": "message", "role": "developer",
                "content": [{"type": "input_text", "text": request.system_prompt}],
            })));
        }
        input.splice(0..0, prefix);
    }

    let effort = if config.supports_reasoning_effort {
        request
            .params
            .effort
            .effective
            .selector()
            .and_then(effort_wire)
    } else {
        None
    };
    let summary = if config.supports_reasoning_summary {
        request.params.thinking_summary.as_openai_wire()
    } else {
        None
    };
    let reasoning = if effort.is_some() || summary.is_some() || responses_lite {
        Some(ReasoningRequest {
            effort,
            context: responses_lite.then_some(ReasoningContext::AllTurns),
            summary,
        })
    } else {
        None
    };
    let text = if config.supports_verbosity {
        Some(TextRequest {
            verbosity: crate::common::verbosity_wire(request.params.verbosity),
        })
    } else {
        None
    };
    let prompt_cache_key = config
        .supports_prompt_cache_key
        .then(|| request.prompt_cache_key(&config.base_url, config.mode));
    let include: Vec<&'static str> = if config.supports_encrypted_reasoning {
        vec!["reasoning.encrypted_content"]
    } else {
        Vec::new()
    };
    // Responses Lite does not support server-side compaction. Keep the Lite
    // request shape intact and suppress context management even if a stale or
    // direct caller supplies compaction metadata.
    let context_management = if config.supports_compaction && !responses_lite {
        request.compaction.map(|compaction| {
            vec![ContextManagementRequest {
                ty: "compaction",
                compact_threshold: Some(compaction.compact_threshold.unwrap_or_else(|| {
                    provider_default_compaction_threshold(config.raw_context_window)
                })),
            }]
        })
    } else {
        None
    };

    // Hash before removing Lite tools: the chain, not the latest caller,
    // owns that developer item. Tool choice is intentionally per turn
    // (local summary disables tools). Never serialize history for this test.
    let mut shape = blake3::Hasher::new();
    let compact_shape = serde_json::to_writer(
        &mut shape,
        &(
            &config.model_id,
            responses_lite,
            &tools,
            &reasoning,
            &text,
            &include,
            &prompt_cache_key,
            request
                .params
                .service_tier
                .map(tau_proto::ServiceTier::as_wire),
            &context_management,
        ),
    )
    .ok()
    .map(|()| shape.finalize());
    if responses_lite {
        tools.clear();
    }

    ResponsesRequest {
        compact_shape,
        model: config.model_id.clone(),
        input,
        // ChatGPT/Codex rejects `store: true`, even when chaining with a
        // `previous_response_id`, so the provider owns this endpoint quirk.
        store: Some(false),
        tools,
        tool_choice,
        parallel_tool_calls: Some(!responses_lite),
        reasoning,
        text,
        include,
        prompt_cache_key,
        service_tier: request
            .params
            .service_tier
            .map(tau_proto::ServiceTier::as_wire),
        context_management,
        previous_response_id,
        client_metadata: None,
    }
}

fn provider_default_compaction_threshold(
    raw_context_window: tau_proto::TokenCount,
) -> tau_proto::TokenCount {
    tau_proto::TokenCount::new((raw_context_window.get() * 9 / 10).max(1000))
}

/// Compare only historical input and replacement using ordinary request
/// lowering. The trailing native trigger (or local summary instruction) is not
/// history.
pub(crate) fn compaction_input_bytes(
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    replacement: &[ContextItem],
) -> Result<tau_proto::CompactionInputBytes, LlmError> {
    let before = build_input_items(
        config,
        borrowed_context_items(request.context).filter(|item| !item.is_compaction_trigger()),
        config.mode.is_lite_compatibility(),
        false,
    );
    let after = build_input_items(
        config,
        replacement.iter().map(BorrowedContextItem::Context),
        config.mode.is_lite_compatibility(),
        false,
    );
    Ok(tau_proto::CompactionInputBytes {
        before: serde_json::to_vec(&before).map_err(LlmError::Json)?.len() as u64,
        after: serde_json::to_vec(&after).map_err(LlmError::Json)?.len() as u64,
    })
}

/// Lower an assembled harness context through the production Standard Codex
/// input builder without opening a provider connection.
#[cfg(feature = "test-support")]
#[must_use]
pub fn test_context_input(context: &tau_proto::PromptContext) -> serde_json::Value {
    let config = crate::config_for_model_mode(
        &tau_proto::ModelName::new("gpt-5.6-sol"),
        "test-token".into(),
        None,
        ResponsesMode::Standard,
    );
    serde_json::to_value(build_input_items(
        &config,
        borrowed_context_items(context),
        false,
        false,
    ))
    .expect("serialize test context input")
}

fn build_input_items<'a>(
    config: &ResponsesConfig,
    input_items: impl Clone + Iterator<Item = BorrowedContextItem<'a>>,
    responses_lite: bool,
    preserve_compaction_trigger: bool,
) -> Vec<ResponsesInputItem> {
    // A model switch can disable new inline compactions without undoing
    // earlier ones. Standalone windows already replaced their prefix.
    let input_start = input_items
        .clone()
        .enumerate()
        .filter_map(|(index, item)| {
            matches!(item, BorrowedContextItem::InlineCompaction(_)).then_some(index)
        })
        .last()
        .unwrap_or(0);
    let mut input = Vec::new();
    let mut image_budget = ImageRequestBudget {
        supported: crate::supports_image_tool_results(&config.model_id),
        audio: config.model_id == crate::GPT_6_3_ASTRA,
        responses_lite,
        image_bytes: 0,
        data_url_bytes: 0,
    };
    for item in input_items.skip(input_start) {
        if responses_lite && !preserve_compaction_trigger && item.is_compaction_trigger() {
            continue;
        }
        convert_borrowed_context_item(item, &mut image_budget, &mut input);
    }
    input
}

/// WebSocket wrapper around a Responses request. The OpenAI WS guide requires
/// every client message to carry `type: "response.create"` at the top level.
/// `#[serde(flatten)]` keeps the request fields beside that envelope tag.
#[derive(Serialize)]
pub struct WsResponseCreate {
    #[serde(rename = "type")]
    ty: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    generate: Option<bool>,
    #[serde(flatten)]
    body: ResponsesRequest,
}

/// Build the JSON envelope to send over a WebSocket text frame for
/// one turn. Reuses the regular Responses request builder for the body — the
/// deltas are the top-level `type` tag and per-request Responses Lite metadata.
pub(super) fn build_ws_envelope(
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    cached_response_anchor: Option<&CachedResponseAnchor>,
    generate: Option<bool>,
) -> WsResponseCreate {
    let mut body = build_request(config, request, cached_response_anchor);
    body.client_metadata = Some(ResponsesClientMetadata {
        originator: "tau",
        routing_hint: match body.service_tier {
            Some(tier) => format!("model={};tier={tier}", config.model_id),
            None => format!("model={}", config.model_id),
        },
        responses_lite: config.mode.is_lite_compatibility().then_some("true"),
    });
    WsResponseCreate {
        ty: "response.create",
        generate,
        body,
    }
}

/// Return the exact unchained WebSocket request size for one fully lowered
/// prompt.
pub(crate) fn full_ws_request_bytes(
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
) -> Result<u64, LlmError> {
    require_resolved_images(config, request.context)?;
    let envelope = build_ws_envelope(config, request, None, Some(true));
    serde_json::to_vec(&envelope)
        .map_err(LlmError::Json)
        .and_then(|encoded| {
            u64::try_from(encoded.len()).map_err(|_| {
                LlmError::InvalidResponse("serialized request is too large".to_owned())
            })
        })
}

/// Measure the unchained standalone fallback frame before media admission.
#[cfg(test)]
pub(crate) fn compact_ws_request_bytes(
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
) -> Result<u64, LlmError> {
    require_resolved_images(config, request.context)?;
    let envelope = build_ws_envelope(config, request, None, None);
    serde_json::to_vec(&envelope)
        .map_err(LlmError::Json)
        .and_then(|encoded| {
            u64::try_from(encoded.len()).map_err(|_| {
                LlmError::InvalidResponse(
                    "serialized compact WebSocket request is too large".to_owned(),
                )
            })
        })
}

// ---------------------------------------------------------------------------
// Phase capture
// ---------------------------------------------------------------------------

/// Extracts the assistant-phase label off a Responses-API `output_item.*`
/// item, when the item is an assistant `message`
/// carrying a known `phase` wire string. Returns `None` for items
/// that aren't messages, messages without a `phase` field, or wire
/// strings we don't recognize (forward-compatible: an unknown future
/// value stays untyped and can replay in the raw sidecar).
fn parse_phase_from_item(item: &serde_json::Value) -> Option<tau_proto::MessagePhase> {
    if item.get("type").and_then(serde_json::Value::as_str)? != "message" {
        return None;
    }
    match item.get("phase")?.as_str()? {
        "commentary" => Some(tau_proto::MessagePhase::Commentary),
        "partial_answer" => Some(tau_proto::MessagePhase::PartialAnswer),
        "final_answer" => Some(tau_proto::MessagePhase::FinalAnswer),
        _ => None,
    }
}

fn message_text_from_output_item(item: &serde_json::Value) -> Option<String> {
    let mut text = String::new();

    for part in item
        .get("content")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        if is_responses_text_part(part)
            && let Some(part_text) = responses_text_part_text(part)
        {
            text.push_str(part_text);
        }
    }

    if text.is_empty() { None } else { Some(text) }
}

fn convert_tool_definition(tool: &tau_proto::ToolDefinition) -> serde_json::Value {
    let model_visible_name = tool.model_visible_name.as_ref().unwrap_or(&tool.name);
    match tool.tool_type {
        tau_proto::ToolType::Function => {
            let mut wire = serde_json::json!({
                "type": "function",
                "name": encode_tool_name(model_visible_name),
                "strict": serde_json::Value::Null,
            });
            if let Some(ref desc) = tool.description {
                wire["description"] = serde_json::Value::String(desc.clone());
            }
            if let Some(ref params) = tool.parameters {
                wire["parameters"] = params.clone();
            }
            wire
        }
        tau_proto::ToolType::Custom => {
            let mut wire = serde_json::json!({
                "type": "custom",
                "name": encode_tool_name(model_visible_name),
            });
            if let Some(ref desc) = tool.description {
                wire["description"] = serde_json::Value::String(desc.clone());
            }
            if let Some(ref format) = tool.format {
                wire["format"] = serialize_tool_format(format);
            }
            wire
        }
    }
}

/// Lower one separately namespaced provider-hosted tool without making it a
/// client-executed Function or Custom definition.
fn convert_hosted_tool_definition(tool: &tau_proto::HostedToolDefinition) -> serde_json::Value {
    match tool {
        tau_proto::HostedToolDefinition::WebSearch {
            access,
            context_size,
            allowed_domains,
        } => {
            let mut value = serde_json::json!({
                "type": "web_search",
                "external_web_access": matches!(access, tau_proto::ProviderWebSearchAccess::Live),
            });
            if let Some(context_size) = context_size {
                value["search_context_size"] = serde_json::json!(match context_size {
                    tau_proto::WebSearchContextSize::Low => "low",
                    tau_proto::WebSearchContextSize::Medium => "medium",
                    tau_proto::WebSearchContextSize::High => "high",
                });
            }
            if !allowed_domains.is_empty() {
                value["filters"] = serde_json::json!({ "allowed_domains": allowed_domains });
            }
            value
        }
    }
}

fn serialize_tool_format(format: &tau_proto::ToolFormat) -> serde_json::Value {
    match format {
        tau_proto::ToolFormat::Text => serde_json::json!({
            "type": "text",
        }),
        tau_proto::ToolFormat::Grammar { syntax, definition } => serde_json::json!({
            "type": "grammar",
            "syntax": match syntax {
                tau_proto::ToolGrammarSyntax::Lark => "lark",
                tau_proto::ToolGrammarSyntax::Regex => "regex",
            },
            "definition": definition,
        }),
    }
}

// ---------------------------------------------------------------------------
// Tool name encoding
// ---------------------------------------------------------------------------

/// Encode tool name for the API: replace non-`[a-zA-Z0-9_-]` with `_`.
fn encode_tool_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Conversation conversion
// ---------------------------------------------------------------------------

fn convert_context_item(
    item: &ContextItem,
    image_budget: &mut ImageRequestBudget,
    out: &mut Vec<ResponsesInputItem>,
) {
    convert_borrowed_context_item(BorrowedContextItem::Context(item), image_budget, out);
}

/// Lowers one borrowed canonical context item without materializing its
/// wrapper.
fn convert_borrowed_context_item(
    item: BorrowedContextItem<'_>,
    image_budget: &mut ImageRequestBudget,
    out: &mut Vec<ResponsesInputItem>,
) {
    let item = match item {
        BorrowedContextItem::Context(item) | BorrowedContextItem::InlineCompaction(item) => item,
        BorrowedContextItem::ToolResult(result) => {
            return convert_tool_result_item(result, image_budget, out);
        }
    };
    match item {
        ContextItem::Message(msg) if msg.role != ContextRole::Assistant => {
            convert_input_message(msg, image_budget, out);
        }
        ContextItem::Message(msg) if msg.role == ContextRole::Assistant => {
            convert_assistant_message(msg, out);
        }
        ContextItem::ToolCall(call) => convert_tool_call_item(call, out),
        ContextItem::ToolResult(result) => convert_tool_result_item(result, image_budget, out),
        ContextItem::ReasoningText(_) | ContextItem::LocalCompactionNarrative(_) => {}
        ContextItem::Reasoning(item) => {
            convert_opaque_provider_item(item, out);
        }
        ContextItem::CompactionTrigger => {
            out.push(ResponsesInputItem::json(serde_json::json!({
                "type": "compaction_trigger",
            })));
        }
        ContextItem::Compaction(item) | ContextItem::UnknownProviderItem(item) => {
            convert_opaque_provider_item(item, out);
        }
        ContextItem::Message(_) => {}
    }
}

fn convert_opaque_provider_item(
    item: &tau_proto::OpaqueProviderItem,
    out: &mut Vec<ResponsesInputItem>,
) {
    // Canonical construction already parsed this exact JSON. The assertion
    // documents that `RawValue` rejection here would be an internal contract
    // violation rather than a provider-input error or a fallback condition.
    if item.value().as_map().is_some_and(|map| {
        map.iter()
            .any(|(key, _)| key.as_text() == Some(REPLAY_METADATA))
    }) {
        let mut projected: serde_json::Value =
            serde_json::from_str(item.raw_json()).expect("validated opaque JSON");
        if projected
            .as_object_mut()
            .is_some_and(project_replay_metadata)
        {
            out.push(ResponsesInputItem::json(projected));
            return;
        }
    }
    let raw_item = ResponsesInputItem::raw_json(item.raw_json())
        .expect("validated opaque provider raw JSON must lower");
    out.push(raw_item);
}

fn convert_input_message(
    msg: &MessageItem,
    image_budget: &mut ImageRequestBudget,
    out: &mut Vec<ResponsesInputItem>,
) {
    let mut text_items: Vec<serde_json::Value> = msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentPart::Text { text }
            | ContentPart::SyntheticCompactionSummary { text }
            | ContentPart::HarnessInternalText { text, .. } => Some(serde_json::json!({
                "type": "input_text",
                "text": text,
            })),
            ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => None,
        })
        .collect();
    if text_items.is_empty() {
        return;
    }
    if msg.role == ContextRole::ToolData && !msg.provider_content.is_empty() {
        if image_budget.supported {
            append_images(&mut text_items, &msg.provider_content, image_budget);
        } else {
            text_items.push(serde_json::json!({"type":"input_text","text":"[image omitted: this provider route does not support image tool output]"}));
        }
    }
    // The name labels the carrier, not a callable tool or a producer inferred
    // from the payload. Paired results take the separate ToolResultItem path.
    let item = match msg.role {
        ContextRole::ToolData => serde_json::json!({
            "type": "function_call_output",
            "namespace": "agent",
            "name": "tool_data",
            "output": text_items,
        }),
        ContextRole::System | ContextRole::Developer => {
            serde_json::json!({"role": "developer", "content": text_items})
        }
        ContextRole::User => serde_json::json!({"role": "user", "content": text_items}),
        ContextRole::Assistant => unreachable!("assistant has a separate lowering path"),
    };
    out.push(if msg.role == ContextRole::ToolData {
        ResponsesInputItem::tool_output(item)
    } else {
        ResponsesInputItem::json(item)
    });
}

fn convert_assistant_message(msg: &MessageItem, out: &mut Vec<ResponsesInputItem>) {
    let text_parts = assistant_message_text_parts(msg);
    if text_parts.is_empty() {
        return;
    }

    if let Some(raw_item) = convert_raw_assistant_message(msg, &text_parts) {
        out.push(raw_item);
        return;
    }

    let mut item = serde_json::json!({
        "type": "message",
        "role": "assistant",
        "content": [rebuilt_output_text_part(&text_parts.join("\n"))],
    });
    if let Some(phase) = msg.phase.map(tau_proto::MessagePhase::as_openai_wire) {
        item["phase"] = serde_json::Value::String(phase.to_owned());
    }
    out.push(ResponsesInputItem::json(item));
}

fn assistant_message_text_parts(msg: &MessageItem) -> Vec<&str> {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentPart::Text { text }
            | ContentPart::SyntheticCompactionSummary { text }
            | ContentPart::HarnessInternalText { text, .. } => Some(text.as_str()),
            ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => None,
        })
        .collect()
}

fn convert_raw_assistant_message(
    msg: &MessageItem,
    text_parts: &[&str],
) -> Option<ResponsesInputItem> {
    let raw_json = msg.responses_raw_json.as_deref()?;
    let mut item: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    if !is_responses_assistant_message(&item) {
        return None;
    }
    let mut edited = project_replay_metadata(item.as_object_mut()?);
    if !raw_message_text_matches(&item, text_parts) {
        replay_text::project(item.as_object_mut()?, text_parts);
        edited = true;
    }
    // A future string is replay syntax, not a new typed phase. A known
    // contradictory or malformed phase must still yield to typed history.
    let raw_phase = item.get("phase");
    let matches = match msg.phase {
        Some(phase) => {
            raw_phase.and_then(serde_json::Value::as_str) == Some(phase.as_openai_wire())
        }
        None => {
            raw_phase.is_none()
                || (raw_phase.is_some_and(serde_json::Value::is_string)
                    && parse_phase_from_item(&item).is_none())
        }
    };
    if !matches {
        if let Some(phase) = msg.phase {
            item["phase"] = phase.as_openai_wire().into();
        } else {
            item.as_object_mut()?.remove("phase");
        }
        edited = true;
    }
    if edited {
        Some(ResponsesInputItem::json(item))
    } else {
        ResponsesInputItem::raw_json(raw_json)
    }
}

fn is_responses_assistant_message(item: &serde_json::Value) -> bool {
    item.get("type").and_then(serde_json::Value::as_str) == Some("message")
        && item.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
}

fn raw_message_text_parts(item: &serde_json::Value) -> Option<Vec<&str>> {
    let content = item.get("content")?.as_array()?;
    let mut parts = Vec::new();
    for part in content {
        if is_responses_text_part(part) {
            parts.push(part.get("text")?.as_str()?);
        }
    }
    Some(parts)
}

fn raw_message_text_matches(item: &serde_json::Value, text_parts: &[&str]) -> bool {
    // Captured Responses items may split one Tau semantic assistant text across
    // multiple provider content parts. Treat exact part equality and identical
    // concatenated text as a match so unchanged replay preserves provider-owned
    // part ids, annotations, and unknown part fields.
    raw_message_text_parts(item).is_some_and(|raw_parts| {
        raw_parts == text_parts || raw_parts.concat() == text_parts.join("\n")
    })
}

fn is_responses_text_part(part: &serde_json::Value) -> bool {
    matches!(
        part.get("type").and_then(serde_json::Value::as_str),
        Some("output_text") | Some("text")
    ) && responses_text_part_text(part).is_some()
}

fn responses_text_part_text(part: &serde_json::Value) -> Option<&str> {
    part.get("text").and_then(serde_json::Value::as_str)
}

fn rebuilt_message_content(text_parts: &[&str]) -> serde_json::Value {
    serde_json::Value::Array(
        text_parts
            .iter()
            .map(|text| rebuilt_output_text_part(text))
            .collect(),
    )
}

fn rebuilt_output_text_part(text: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "output_text",
        "text": text,
        "annotations": [],
    })
}

fn convert_tool_call_item(call: &ToolCallItem, out: &mut Vec<ResponsesInputItem>) {
    match call.tool_type {
        tau_proto::ToolType::Function => {
            out.push(ResponsesInputItem::json(convert_function_call_item(call)));
        }
        tau_proto::ToolType::Custom => {
            out.push(ResponsesInputItem::json(convert_custom_tool_call_item(
                call,
            )));
        }
    }
}

fn convert_function_call_item(call: &ToolCallItem) -> serde_json::Value {
    let id_str = call.call_id.as_str();
    let arguments = function_call_arguments_json(call);
    let mut item = responses_tool_call_base(call, "fc_");
    item.insert("type".to_owned(), serde_json::json!("function_call"));
    item.insert("call_id".to_owned(), serde_json::json!(id_str));
    item.insert(
        "name".to_owned(),
        serde_json::json!(encode_tool_name(call.name.as_str())),
    );
    item.insert("arguments".to_owned(), serde_json::json!(arguments));
    serde_json::Value::Object(item)
}

fn function_call_arguments_json(call: &ToolCallItem) -> String {
    call.raw_arguments_json.clone().unwrap_or_else(|| {
        let args_json = cbor_to_json(&call.arguments);
        serde_json::to_string(&args_json).unwrap_or_default()
    })
}

fn convert_custom_tool_call_item(call: &ToolCallItem) -> serde_json::Value {
    let id_str = call.call_id.as_str();
    let input = match &call.arguments {
        tau_proto::CborValue::Text(text) => text.clone(),
        other => serde_json::to_string(&cbor_to_json(other)).unwrap_or_default(),
    };
    let mut item = responses_tool_call_base(call, "ctc_");
    item.insert("type".to_owned(), serde_json::json!("custom_tool_call"));
    item.insert("call_id".to_owned(), serde_json::json!(id_str));
    item.insert(
        "name".to_owned(),
        serde_json::json!(encode_tool_name(call.name.as_str())),
    );
    item.insert("input".to_owned(), serde_json::json!(input));
    serde_json::Value::Object(item)
}

const REPLAY_METADATA: &str = "internal_chat_message_metadata_passthrough";

/// Codex treats these four members as producer-only telemetry or host
/// attestations. Never remove a similarly named member elsewhere in the item.
fn project_replay_metadata(item: &mut serde_json::Map<String, serde_json::Value>) -> bool {
    let Some(metadata) = item
        .get_mut(REPLAY_METADATA)
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    let mut changed = false;
    for key in [
        "content_token_count",
        "cell_id",
        "executed_tool_calls",
        "tool_calls_complete",
    ] {
        changed |= metadata.remove(key).is_some();
    }
    changed
}

fn responses_tool_call_base(
    call: &ToolCallItem,
    fallback_id_prefix: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut item = serde_json::Map::new();
    if let Some(envelope) = &call.responses_envelope {
        if let Some(extra_fields) = &envelope.extra_fields
            && let serde_json::Value::Object(extra) = cbor_to_json(extra_fields)
        {
            item.extend(extra);
            project_replay_metadata(&mut item);
        }
        if let Some(status) = &envelope.status {
            item.insert("status".to_owned(), serde_json::json!(status));
        }
    }
    let item_id = call
        .responses_envelope
        .as_ref()
        .and_then(|envelope| envelope.item_id.as_deref())
        .map(str::to_owned)
        .unwrap_or_else(|| prefixed_provider_item_id(call.call_id.as_str(), fallback_id_prefix));
    item.insert("id".to_owned(), serde_json::json!(item_id));
    item
}

fn prefixed_provider_item_id(id: &str, prefix: &str) -> String {
    if id.starts_with(prefix) {
        id.to_owned()
    } else {
        format!("{prefix}{id}")
    }
}

struct ImageRequestBudget {
    /// Whether this route can receive audio in native and background outputs.
    audio: bool,
    /// Whether this exact model and Responses surface is audited for image
    /// output.
    supported: bool,
    /// Whether the final request uses Responses Lite and must omit detail
    /// labels.
    responses_lite: bool,
    /// Aggregate canonical image bytes admitted to this request.
    image_bytes: usize,
    /// Aggregate base64 data-URL bytes admitted to this request.
    data_url_bytes: usize,
}

fn convert_tool_result_item(
    result: &ToolResultItem,
    image_budget: &mut ImageRequestBudget,
    out: &mut Vec<ResponsesInputItem>,
) {
    let output_type = match result.tool_type {
        tau_proto::ToolType::Function => "function_call_output",
        tau_proto::ToolType::Custom => "custom_tool_call_output",
    };
    out.push(ResponsesInputItem::tool_output(serde_json::json!({
        "type": output_type,
        "call_id": result.call_id,
        "output": convert_tool_result_output(result, image_budget),
    })));
}

fn convert_tool_result_output(
    result: &ToolResultItem,
    image_budget: &mut ImageRequestBudget,
) -> serde_json::Value {
    let text = result.render_provider_text();
    if !matches!(result.status, ToolResultStatus::Success) || result.provider_content.is_empty() {
        return serde_json::Value::String(text);
    }
    if !image_budget.supported {
        return serde_json::Value::String(format!(
            "{text}\n[image omitted: this provider route does not support native image tool output]"
        ));
    }

    let mut content = vec![serde_json::json!({
        "type": "input_text",
        "text": text,
    })];
    append_images(&mut content, &result.provider_content, image_budget);
    serde_json::Value::Array(content)
}

/// Charge paired results and standalone output against the same request.
fn append_images(
    content: &mut Vec<serde_json::Value>,
    parts: &[tau_proto::ToolResultContentPart],
    image_budget: &mut ImageRequestBudget,
) {
    for (index, part) in parts.iter().enumerate() {
        use tau_proto::ToolResultContentPart;
        let (label, mime, data) = match part {
            ToolResultContentPart::Image(image) => {
                ("image", image.media_type.mime_type(), &image.data)
            }
            ToolResultContentPart::Audio(audio) if image_budget.audio => {
                let Some(mime) = tau_proto::audio_mime_type(&audio.data) else {
                    let reason = if audio.data.is_empty() {
                        "prepared blob not found"
                    } else {
                        "unknown format"
                    };
                    content.push(serde_json::json!({"type":"input_text","text":format!("[audio {} unavailable: {reason}]", index + 1)}));
                    continue;
                };
                ("audio", mime, &audio.data)
            }
            _ => {
                content.push(serde_json::json!({"type":"input_text","text":"[audio omitted: unsupported provider route]"}));
                continue;
            }
        };
        if data.is_empty() {
            content.push(serde_json::json!({"type":"input_text","text":format!("[{label} {} unavailable: prepared blob not found]", index + 1)}));
            continue;
        }
        let encoded_len = data.len().div_ceil(3).saturating_mul(4);
        let prefix_len = "data:;base64,".len() + mime.len();
        let data_url_len = prefix_len.saturating_add(encoded_len);
        let next_image_bytes = image_budget.image_bytes.saturating_add(data.len());
        let next_data_url_bytes = image_budget.data_url_bytes.saturating_add(data_url_len);
        if MAX_REQUEST_IMAGE_BYTES < next_image_bytes
            || MAX_REQUEST_IMAGE_DATA_URL_BYTES < next_data_url_bytes
        {
            content.push(serde_json::json!({
                "type": "input_text",
                "text": format!("[{label} omitted: aggregate provider {label} request limit exceeded]"),
            }));
            continue;
        }
        image_budget.image_bytes = next_image_bytes;
        image_budget.data_url_bytes = next_data_url_bytes;
        let encoded = path_base64_engine::general_purpose::STANDARD.encode(data);
        if part.media() == tau_proto::ToolMedia::Audio {
            content.push(serde_json::json!({"type":"input_audio","audio_url":format!("data:{mime};base64,{encoded}")}));
            continue;
        }
        let mut input_image = serde_json::json!({
            "type": "input_image",
            "image_url": format!(
                "data:{mime};base64,{encoded}"
            ),
        });
        if !image_budget.responses_lite {
            input_image["detail"] = serde_json::json!("high");
        }
        content.push(input_image);
    }
}

pub(super) fn redact_image_data_urls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text)
            if text.starts_with("data:image/") || text.starts_with("data:audio/") =>
        {
            use sha2::Digest as _;

            let media_type = text
                .strip_prefix("data:")
                .and_then(|text| text.split(';').next())
                .unwrap_or("image");
            let digest = sha2::Sha256::digest(text.as_bytes());
            *text = format!(
                "<{media_type}; base64 omitted; {} encoded bytes; sha256={digest:x}>",
                text.len(),
            );
        }
        serde_json::Value::Array(values) => {
            for value in values {
                redact_image_data_urls(value);
            }
        }
        serde_json::Value::Object(fields) => {
            for value in fields.values_mut() {
                redact_image_data_urls(value);
            }
        }
        _ => {}
    }
}

fn duration_micros_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod curated_vcr_tests;
#[cfg(test)]
mod tests;
