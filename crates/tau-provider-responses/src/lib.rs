//! Generic public API-key Responses backend over HTTP/SSE or WebSocket.
//!
//! This intentionally does not share the private ChatGPT/Codex WebSocket
//! implementation. It sends a complete typed transcript on every turn.

mod cache_diagnostic;
mod compact_diagnostics;
mod deadlines;
mod debug_capture;
mod decoded_event;
mod prepared_sse_request;
mod websocket;

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

pub use compact_diagnostics::CompactDiagnostics;
pub use prepared_sse_request::{PrepareSseRequestError, PreparedSseRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
#[cfg(test)]
use tau_proto::ToolResultStatus;
use tau_proto::{
    ContentPart, ContextItem, ContextRole, MessageItem, ModelName, NativeReasoningEffort,
    ProviderStopReason, ProviderTokenUsage, ReasoningTextItem, ReasoningTextKind,
    ResponsesToolCallEnvelope, ToolCallItem, ToolChoice, ToolDefinition, ToolType,
};
use tau_provider::cache_diagnostic::CacheDiagnostics;
use tau_provider::retry_policy::{RetryClass, RetryDecision, classify_error_code};
use tau_provider::{
    StreamRepetition, StreamRepetitionGuard, StreamRepetitionKey,
    private_attempt_trace as private_trace, provider_attempt_timing as attempt_timing,
};
use tokio::runtime as path_tokio_runtime;

use self::debug_capture::DebugCapture;

const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HTTP_ERROR_BODY_BYTES: u64 = 64 * 1024;
const MAX_EVENT_BYTES: usize = 1024 * 1024;
/// Bounded route-specific notice for typed images omitted from text-only
/// Responses function-call output.
const IMAGE_OMISSION_MARKER: &str =
    "[image omitted: Responses does not support native image tool output]";
/// Maximum distinct provider output positions accepted in one bounded attempt.
const MAX_OUTPUT_ITEMS: u32 = 1024;
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(test)]
std::thread_local! {
    /// Counts complete display-slot snapshots created by parser state.
    static PROGRESS_MATERIALIZATIONS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

/// Append-only buffer and scan cursor for one HTTP/SSE response.
#[derive(Default)]
struct SseLineBuffer {
    /// Bytes not yet discarded after complete-line processing.
    bytes: Vec<u8>,
    /// First byte not yet inspected for a newline.
    scan_cursor: usize,
    /// Prefix ending after the final complete line returned to the parser.
    line_start: usize,
    /// Number of bytes inspected by newline discovery in tests.
    #[cfg(test)]
    inspected_bytes: usize,
}

/// Whether complete-line processing should continue through the current pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SseLineControl {
    /// Parse the next complete line.
    Continue,
    /// Stop after the current line, such as after a terminal event.
    Break,
}

impl SseLineBuffer {
    /// Append a decoded response chunk without rescanning the retained
    /// residual.
    fn append(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
    }

    /// Return the next complete line as a content range without allocating
    /// provider-controlled per-line metadata.
    fn next_complete_line(&mut self) -> Option<Range<usize>> {
        let line_start = self.consumed();
        for index in self.scan_cursor..self.bytes.len() {
            #[cfg(test)]
            {
                self.inspected_bytes += 1;
            }
            if self.bytes[index] != b'\n' {
                continue;
            }
            self.scan_cursor = index + 1;
            self.line_start = index + 1;
            let mut content_end = index;
            while line_start < content_end && self.bytes[content_end - 1] == b'\r' {
                content_end -= 1;
            }
            return Some(line_start..content_end);
        }
        self.scan_cursor = self.bytes.len();
        None
    }

    /// Validate the incomplete line retained after complete-line processing.
    fn validate_residual(&self) -> Result<(), Error> {
        if MAX_EVENT_BYTES < self.bytes.len().saturating_sub(self.consumed()) {
            return Err(Error::StreamFailure);
        }
        Ok(())
    }

    /// Borrow bytes retained for the current parsing pass.
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Discard the parsed prefix once after all complete lines have been
    /// applied.
    fn compact(&mut self) {
        let consumed = self.consumed();
        if consumed == 0 {
            return;
        }
        self.bytes.drain(..consumed);
        self.scan_cursor -= consumed;
        self.line_start = 0;
    }

    /// Return the prefix ending after the final complete line.
    fn consumed(&self) -> usize {
        self.line_start
    }

    /// Return deterministic newline-discovery work for scaling tests.
    #[cfg(test)]
    fn inspected_bytes(&self) -> usize {
        self.inspected_bytes
    }
}

/// Decode, validate, and apply complete lines in wire order, then compact once.
fn process_complete_sse_lines(
    pending: &mut SseLineBuffer,
    mut apply: impl FnMut(&str) -> Result<SseLineControl, Error>,
) -> Result<SseLineControl, Error> {
    let mut control = SseLineControl::Continue;
    while let Some(range) = pending.next_complete_line() {
        let line = String::from_utf8_lossy(&pending.bytes()[range]);
        if MAX_EVENT_BYTES < line.len() {
            pending.compact();
            return Err(Error::StreamFailure);
        }
        match apply(&line) {
            Ok(SseLineControl::Continue) => {}
            Ok(SseLineControl::Break) => {
                control = SseLineControl::Break;
                break;
            }
            Err(error) => {
                pending.compact();
                return Err(error);
            }
        }
    }
    pending.compact();
    if control == SseLineControl::Continue {
        pending.validate_residual()?;
    }
    Ok(control)
}

/// Wire transport selected explicitly by a public Responses profile.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    /// HTTP request with a server-sent event response stream.
    #[default]
    Sse,
    /// One WebSocket connection and `response.create` exchange per finite
    /// attempt.
    Websocket,
}

/// Resolved endpoint configuration for one public Responses attempt.
#[derive(Clone)]
pub struct AttemptConfig {
    /// Whether this endpoint accepts unpaired `agent.tool_data` function
    /// outputs.
    pub standalone_tool_outputs: bool,
    /// Base URL without the `/responses` suffix.
    pub base_url: String,
    /// Optional bearer credential.
    pub api_key: String,
    /// Requested output token cap, or zero to omit it.
    pub max_output_tokens: u32,
    /// Explicit wire transport; omitted profile values resolve to SSE.
    pub transport: Transport,
    /// Optional exact OpenAI prompt-cache policy selected for this route.
    pub prompt_cache: Option<PromptCachePolicy>,
}

impl AttemptConfig {
    /// Split the prompt at its renderer-certified boundary on supported public
    /// routes. Missing or invalid metadata preserves the unsplit instructions.
    pub fn developer_prompt_parts<'a>(
        &self,
        model: &AttemptModel,
        prompt: &'a tau_proto::AgentPromptCreated,
    ) -> Option<(&'a str, &'a str)> {
        if self.base_url.trim_end_matches('/') != "https://api.openai.com/v1"
            || !matches!(model.id.as_str(), "gpt-6.2-astra" | "gpt-6.2-sol")
        {
            return None;
        }
        prompt
            .system_prompt
            .split_at_checked(prompt.reusable_system_prompt_bytes?)
            .filter(|(prefix, _)| !prefix.trim().is_empty())
    }
}

/// Exact OpenAI prompt-cache controls supported by public Responses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PromptCachePolicy {
    /// Select whether OpenAI or Tau chooses the cache breakpoint.
    pub mode: PromptCacheMode,
    /// Select the cache lifetime independently from the breakpoint mode.
    pub ttl: PromptCacheTtl,
}

/// Public Responses cache breakpoint selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptCacheMode {
    /// Let OpenAI select an automatic breakpoint without a Tau content marker.
    Implicit,
    /// Mark Tau's first typed input-text boundary.
    Explicit,
}

/// Public Responses cache lifetime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptCacheTtl {
    /// Request OpenAI's 30-minute cache lifetime.
    Minutes30,
}

impl PromptCacheMode {
    /// Return the exact public Responses wire spelling.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Implicit => "implicit",
            Self::Explicit => "explicit",
        }
    }
}

impl PromptCacheTtl {
    /// Return the exact public Responses wire spelling.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Minutes30 => "30m",
        }
    }
}

/// Model wire identity for one Responses attempt.
#[derive(Clone, Debug)]
pub struct AttemptModel {
    /// Upstream model identifier.
    pub id: ModelName,
}

/// A stable output slot used by the extension sampler.
#[derive(Clone, Debug)]
pub struct AttemptOutputItem {
    /// Provider output index.
    pub output_index: u32,
    /// Typed semantic item.
    pub item: ContextItem,
    /// Display replacement generation for cursor-based transient sampling.
    pub display_generation: DisplayGeneration,
}

/// Opaque identity for one append-compatible display generation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DisplayGeneration(u64);

impl DisplayGeneration {
    /// Return the next replacement identity.
    fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// One borrowed display channel from accepted streaming state.
pub struct DisplayOutput<'a> {
    /// Stable provider output index.
    pub output_index: u32,
    /// Whether this channel is assistant text or full reasoning text.
    pub kind: DisplayOutputKind,
    /// Cumulative UTF-8 text accepted for this channel.
    pub text: &'a str,
    /// Generation changed by a non-append cumulative replacement.
    pub generation: DisplayGeneration,
}

/// Display channel kind exposed to the extension sampler.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisplayOutputKind {
    /// Assistant narrative text.
    Message,
    /// Full reasoning text.
    Reasoning,
}

/// Parsed successful Responses attempt.
#[derive(Debug)]
pub struct AttemptSuccess {
    /// Completed semantic output in provider order.
    pub output_items: Vec<ContextItem>,
    /// Tool-call or end-turn stop reason.
    pub stop_reason: ProviderStopReason,
    /// Reported token usage when present.
    pub usage: Option<ProviderTokenUsage>,
    /// Cumulative response body bytes.
    pub response_bytes_received: u64,
    /// Lightweight terminal display projection into `output_items`.
    terminal_display: Vec<TerminalDisplayItem>,
    /// Exact parser-owned semantic timing qualification at terminal.
    has_timed_semantic_output: bool,
    /// Response identifier for diagnostics only, never chaining.
    pub provider_response_id: Option<String>,
}

/// One terminal display channel backed by an owned durable output item.
#[derive(Clone, Copy, Debug)]
struct TerminalDisplayItem {
    /// Position in `AttemptSuccess::output_items`.
    item_position: usize,
    /// Provider-owned output index.
    output_index: u32,
    /// Replacement generation retained from streaming assembly.
    display_generation: DisplayGeneration,
}

impl AttemptSuccess {
    /// Return whether parser state qualified for first-semantic-output timing.
    #[must_use]
    pub fn has_timed_semantic_output(&self) -> bool {
        self.has_timed_semantic_output
    }

    /// Visit the terminal display projection without cloning durable items.
    pub fn visit_display_output(&self, mut visit: impl FnMut(DisplayOutput<'_>)) {
        for display in &self.terminal_display {
            let Some(item) = self.output_items.get(display.item_position) else {
                continue;
            };
            match item {
                ContextItem::Message(message) => {
                    for part in &message.content {
                        if let ContentPart::Text { text } = part
                            && !text.is_empty()
                        {
                            visit(DisplayOutput {
                                output_index: display.output_index,
                                kind: DisplayOutputKind::Message,
                                text,
                                generation: display.display_generation,
                            });
                        }
                    }
                }
                ContextItem::ReasoningText(reasoning) if !reasoning.text.is_empty() => {
                    visit(DisplayOutput {
                        output_index: display.output_index,
                        kind: DisplayOutputKind::Reasoning,
                        text: &reasoning.text,
                        generation: display.display_generation,
                    });
                }
                _ => {}
            }
        }
    }
}

/// Progress observed while parsing an attempt.
#[derive(Clone, Debug)]
pub struct AttemptProgress {
    /// Response-local accounting only; never completion or chaining authority.
    pub accounting: Box<ResponseAccounting>,
    /// Stable provider-ordered items from the contiguous output-index prefix;
    /// later items wait until every earlier index arrives.
    pub output_items: Vec<AttemptOutputItem>,
    /// Cumulative transport bytes.
    pub response_bytes_received: u64,
    /// Whether this finite attempt has accepted qualifying semantic output for
    /// timing, even if a later authoritative replacement removes that output.
    pub has_timed_semantic_output: bool,
}

/// Scalar evidence observed within one response, independent of output
/// validity.
#[derive(Clone, Default)]
pub struct ResponseAccounting {
    /// Validated token counters, absent when the response supplied none.
    pub usage: Option<ProviderTokenUsage>,
    /// Diagnostic response identity, never a continuation anchor.
    pub provider_response_id: Option<String>,
}

impl std::fmt::Debug for ResponseAccounting {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ResponseAccounting(<redacted>)")
    }
}

/// Read-only accumulated progress exposed to the extension-owned sampler.
///
/// This borrows parser state only for the synchronous callback. Callers can
/// inspect cadence inputs and visit stable display slots without cloning output
/// items. Owned materialization remains available for durable terminal paths.
pub struct AttemptProgressRef<'a> {
    /// Prompt-local parser state borrowed for this callback invocation.
    state: &'a State,
}

impl AttemptProgressRef<'_> {
    /// Materialize the contiguous display slots safe to publish before terminal
    /// validation.
    #[must_use]
    pub fn materialize_output(&self) -> Vec<AttemptOutputItem> {
        self.state.progress_items()
    }

    /// Visit the contiguous cumulative display prefix without cloning semantic
    /// output items.
    pub fn visit_display_output(&self, mut visit: impl FnMut(DisplayOutput<'_>)) {
        self.state.visit_display_output(&mut visit);
    }

    /// Return cumulative provider response bytes.
    #[must_use]
    pub fn response_bytes_received(&self) -> u64 {
        self.state.bytes
    }

    /// Return whether this finite attempt has accepted qualifying semantic
    /// output for first-semantic-output timing, even if a later authoritative
    /// replacement removes that output.
    #[must_use]
    pub fn has_timed_semantic_output(&self) -> bool {
        self.state.semantic_progress_revision != 0
    }
}

/// One synchronous observation from a finite public Responses attempt.
pub enum AttemptUpdate<'a> {
    /// The selected transport is about to poll its first request send or
    /// enqueue its `response.create` frame.
    ///
    /// This occurs exactly once after all pre-dispatch work succeeds, and does
    /// not occur when an attempt exits before that boundary.
    Dispatched(Instant),
    /// Accepted parser state changed or response transport progress was
    /// observed.
    Progress(AttemptProgressRef<'a>),
}

/// Result of one finite attempt.
#[derive(Debug)]
pub enum AttemptOutcome {
    /// The provider completed normally.
    Completed(AttemptSuccess),
    /// The extension may schedule a fresh full-replay attempt.
    Retryable {
        decision: RetryDecision,
        progress: AttemptProgress,
        /// The HTTP status was exactly 401, not 403 or a provider error string.
        canonical_unauthorized: bool,
    },
    /// Cancellation won the attempt.
    Canceled { progress: AttemptProgress },
    /// A closed failure ended the prompt.
    Terminal(AttemptFailure),
}

/// Typed terminal failure from an attempt.
#[derive(Debug)]
pub struct AttemptFailure {
    /// Safe single-line diagnostic, with escaped bounded provider detail when
    /// available.
    pub message: String,
    /// Closed failure classification when known.
    pub failure_kind: Option<tau_proto::ProviderFailureKind>,
    /// Stop reason for a failed response.
    pub stop_reason: ProviderStopReason,
    /// Progress parsed before the terminal failure.
    pub progress: AttemptProgress,
    /// Validated partial assistant prose for an adapter-selected terminal
    /// limit. Ordinary failures leave this empty; tool calls and opaque
    /// items are never retained by this partial-failure path.
    pub output_items: Vec<ContextItem>,
    /// Terminal accounting retained even when an adapter-selected limit stops
    /// inference without retry.
    pub usage: Option<ProviderTokenUsage>,
    /// Upstream terminal identity, never response-id chaining authority.
    pub provider_response_id: Option<String>,
}

#[derive(Debug)]
enum Error {
    EmptyResponse,
    Canceled,
    Outbound(tau_provider::OutboundError),
    Http {
        /// HTTP response status before any semantic output.
        status: u16,
        /// Bounded structured error body.
        body: String,
        /// Trusted Retry-After lower bound captured before consuming the body.
        retry_after: Option<Duration>,
    },
    Provider {
        /// Optional status carried by a post-upgrade provider event.
        status: Option<u16>,
        /// Bounded provider error code, type, or incomplete reason.
        code: Option<String>,
    },
    SseProvider {
        /// Optional status carried by an in-stream provider event.
        status: Option<u16>,
        /// Closed failure kind selected from reviewed structured identifiers.
        failure_kind: Option<tau_proto::ProviderFailureKind>,
        /// Shared retry class selected from reviewed structured identifiers.
        retry_class: RetryClass,
    },
    Json,
    InvalidRequest,
    UnsupportedTool,
    UnsupportedOutput,
    RepetitionDetected(StreamRepetition),
    StreamFailure,
}

impl Error {
    fn retry(&self) -> Option<RetryDecision> {
        match self {
            Self::Canceled
            | Self::InvalidRequest
            | Self::UnsupportedTool
            | Self::UnsupportedOutput
            | Self::RepetitionDetected(_) => None,
            Self::Http {
                status,
                body,
                retry_after,
            } => {
                if failure_kind(*status, body).is_some() {
                    return None;
                }
                let class = classified_http_identifier(body)
                    .as_deref()
                    .map(classify_error_code)
                    .filter(|class| *class != RetryClass::Unknown)
                    .unwrap_or(match status {
                        408 | 425 => RetryClass::Transport,
                        429 => RetryClass::Throttle,
                        500..=599 => RetryClass::Overload,
                        401 | 403 => RetryClass::Auth,
                        _ => RetryClass::Unknown,
                    });
                Some(RetryDecision::new(class).with_retry_after(*retry_after))
            }
            Self::Provider { status, code } => {
                if code
                    .as_deref()
                    .and_then(provider_code_failure_kind)
                    .is_some()
                {
                    return None;
                }
                let class = code
                    .as_deref()
                    .map(classify_error_code)
                    .filter(|class| *class != RetryClass::Unknown)
                    .unwrap_or(match status {
                        Some(408 | 425) => RetryClass::Transport,
                        Some(429) => RetryClass::Throttle,
                        Some(500..=599) => RetryClass::Overload,
                        Some(401 | 403) => RetryClass::Auth,
                        _ => RetryClass::Unknown,
                    });
                if class == RetryClass::Unknown && status.is_some_and(
                    |status| matches!(status, 400 | 402 | 404..=407 | 409..=424 | 426..=428 | 430..=499),
                )
                {
                    None
                } else {
                    Some(RetryDecision::new(class))
                }
            }
            Self::SseProvider {
                status,
                failure_kind,
                retry_class,
            } => {
                if failure_kind.is_some() {
                    return None;
                }
                if *retry_class == RetryClass::Unknown && status.is_some_and(
                    |status| matches!(status, 400 | 402 | 404..=407 | 409..=424 | 426..=428 | 430..=499),
                ) {
                    None
                } else {
                    Some(RetryDecision::new(*retry_class))
                }
            }
            Self::Outbound(error) => Some(RetryDecision::new(match error.kind() {
                tau_provider::OutboundErrorKind::InvalidConfiguration
                | tau_provider::OutboundErrorKind::ProxyAuthentication => RetryClass::Auth,
                tau_provider::OutboundErrorKind::Transport
                | tau_provider::OutboundErrorKind::Deadline
                | tau_provider::OutboundErrorKind::Protocol => RetryClass::Transport,
            })),
            Self::EmptyResponse | Self::Json | Self::StreamFailure => {
                Some(RetryDecision::new(RetryClass::Unknown))
            }
        }
    }

    fn failure_kind(&self) -> Option<tau_proto::ProviderFailureKind> {
        match self {
            Self::Http { status, body, .. } => failure_kind(*status, body),
            Self::Provider { status, code } => {
                if let Some(kind) = code.as_deref().and_then(provider_code_failure_kind) {
                    Some(kind)
                } else if code
                    .as_deref()
                    .map(classify_error_code)
                    .unwrap_or(RetryClass::Unknown)
                    == RetryClass::Unknown
                    && status.is_some_and(
                        |status| matches!(status, 400 | 402 | 404..=407 | 409..=424 | 426..=499),
                    )
                {
                    Some(tau_proto::ProviderFailureKind::RequestRejected)
                } else {
                    None
                }
            }
            Self::SseProvider {
                status,
                failure_kind,
                retry_class,
            } => failure_kind.or_else(|| {
                (*retry_class == RetryClass::Unknown
                    && status.is_some_and(|status| {
                        matches!(
                            status,
                            400 | 402 | 404..=407 | 409..=424 | 426..=499
                        )
                    }))
                .then_some(tau_proto::ProviderFailureKind::RequestRejected)
            }),
            Self::InvalidRequest | Self::UnsupportedTool | Self::UnsupportedOutput => {
                Some(tau_proto::ProviderFailureKind::RequestRejected)
            }
            _ => None,
        }
    }
}

fn provider_code_failure_kind(code: &str) -> Option<tau_proto::ProviderFailureKind> {
    match code {
        "context_length_exceeded" => Some(tau_proto::ProviderFailureKind::ContextWindowExceeded),
        "invalid_request_error" | "invalid_request" | "model_not_found" => {
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        }
        _ => None,
    }
}

/// Classify one structured provider terminal without retaining SSE detail.
fn sse_provider_terminal_error(event: &Value) -> Option<Error> {
    provider_terminal_detail(event).map(|(status, code)| {
        let failure_kind = code.and_then(provider_code_failure_kind);
        let retry_class = code
            .map(classify_error_code)
            .filter(|class| *class != RetryClass::Unknown)
            .unwrap_or(match status {
                Some(408 | 425) => RetryClass::Transport,
                Some(429) => RetryClass::Throttle,
                Some(500..=599) => RetryClass::Overload,
                Some(401 | 403) => RetryClass::Auth,
                _ => RetryClass::Unknown,
            });
        Error::SseProvider {
            status,
            failure_kind,
            retry_class,
        }
    })
}

/// Select the structured fields that own provider-terminal classification.
fn provider_terminal_detail(event: &Value) -> Option<(Option<u16>, Option<&str>)> {
    let ty = event.get("type").and_then(Value::as_str)?;
    if !matches!(ty, "error" | "response.failed" | "response.incomplete") {
        return None;
    }
    if ty == "response.incomplete" && incomplete_reason(event) == Some("max_output_tokens") {
        return None;
    }
    let status = event
        .get("status")
        .or_else(|| event.pointer("/error/status"))
        .or_else(|| event.pointer("/response/status"))
        .or_else(|| event.pointer("/response/error/status"))
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok());
    Some((status, selected_provider_detail(event)))
}

/// Select the canonical structured provider detail that owns classification.
///
/// Context exhaustion wins across the complete canonical envelope, followed by
/// the first detail with a known shared retry class and then the first opaque
/// detail.
fn selected_provider_detail(event: &Value) -> Option<&str> {
    let mut first_detail = None;
    let mut first_known = None;
    for path in [
        "/code",
        "/error/code",
        "/error/type",
        "/response/error/code",
        "/response/error/type",
        "/response/incomplete_details/reason",
    ] {
        let Some(detail) = event.pointer(path).and_then(Value::as_str) else {
            continue;
        };
        if detail == "context_length_exceeded" {
            return Some(detail);
        }
        if first_detail.is_none() {
            first_detail = Some(detail);
        }
        if first_known.is_none() && classify_error_code(detail) != RetryClass::Unknown {
            first_known = Some(detail);
        }
    }
    first_known.or(first_detail)
}

fn failure_kind(status: u16, body: &str) -> Option<tau_proto::ProviderFailureKind> {
    if let Some(identifier) = classified_http_identifier(body) {
        if let Some(kind) = provider_code_failure_kind(&identifier) {
            return Some(kind);
        }
        if classify_error_code(&identifier) != RetryClass::Unknown {
            return None;
        }
    }
    matches!(status, 400 | 404 | 409 | 413 | 422)
        .then_some(tau_proto::ProviderFailureKind::RequestRejected)
}

/// Preserve only the standard trusted header using the shared parsing rules.
fn response_retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| tau_provider::retry_policy::parse_retry_after(value, SystemTime::now()))
}

/// Select the structured HTTP error identifier that owns classification.
///
/// Context exhaustion wins across the complete canonical envelope, followed by
/// the first known retry class and then the first opaque identifier.
fn classified_http_identifier(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let identifiers = [
        Some(&value),
        value.get("error"),
        value
            .get("response")
            .and_then(|response| response.get("error")),
    ]
    .into_iter()
    .flatten()
    .flat_map(|object| {
        ["code", "type"]
            .into_iter()
            .filter_map(|field| object.get(field).and_then(Value::as_str))
    })
    .collect::<Vec<_>>();
    identifiers
        .iter()
        .find(|identifier| **identifier == "context_length_exceeded")
        .or_else(|| {
            identifiers
                .iter()
                .find(|identifier| classify_error_code(identifier) != RetryClass::Unknown)
        })
        .or_else(|| identifiers.first())
        .map(|identifier| (*identifier).to_owned())
}

/// Runs one cancellable full-transcript public Responses attempt.
#[allow(clippy::too_many_arguments)]
pub fn run_attempt(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    on_update: &mut impl FnMut(AttemptProgressRef<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    run_attempt_with_debug(
        prompt,
        config,
        model,
        false,
        &mut |update| {
            if let AttemptUpdate::Progress(progress) = update {
                on_update(progress);
            }
        },
        is_canceled,
        network,
    )
}

/// Run one cancellable full-transcript public Responses attempt with private
/// debug capture controlled by the extension's durable-session policy.
///
/// `on_update` receives an exact-once `AttemptUpdate::Dispatched` observation
/// immediately before the selected transport starts its first request send or
/// `response.create` frame enqueue. Pre-dispatch exits emit no dispatch
/// observation.
#[allow(clippy::too_many_arguments)]
pub fn run_attempt_with_debug(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    debug_provider_requests: bool,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    run_attempt_with_diagnostics(
        prompt,
        config,
        model,
        debug_provider_requests,
        CacheDiagnostics::Off,
        None,
        on_update,
        is_canceled,
        network,
    )
}

/// Run a finite attempt with independent metadata selection and owner-supplied
/// correlation. Neither selection changes exact capture timing or dispatch.
#[allow(clippy::too_many_arguments)]
pub fn run_attempt_with_diagnostics(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    debug_provider_requests: bool,
    cache_diagnostics: CacheDiagnostics,
    provider_attempt: Option<tau_proto::ProviderAttempt>,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    run_selected_attempt(
        prompt,
        config,
        model,
        None,
        debug_provider_requests,
        cache_diagnostics,
        provider_attempt,
        on_update,
        is_canceled,
        network,
    )
}

/// Run one already-lowered full-replay SSE request with the existing parser,
/// cancellation, retry classification and diagnostics.
///
/// The request must name the supplied model, and the config must select SSE.
/// Provider adapters own request policy; this function neither relowers the
/// body nor changes generic Responses terminal semantics.
/// The supplied prompt/config must describe the request's attribution, tools,
/// tool choice and cache controls so owner-derived diagnostics remain accurate.
#[allow(clippy::too_many_arguments)]
pub fn run_prepared_sse_attempt_with_diagnostics(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    request: &PreparedSseRequest,
    debug_provider_requests: bool,
    cache_diagnostics: CacheDiagnostics,
    provider_attempt: Option<tau_proto::ProviderAttempt>,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    run_selected_attempt(
        prompt,
        config,
        model,
        Some(request),
        debug_provider_requests,
        cache_diagnostics,
        provider_attempt,
        on_update,
        is_canceled,
        network,
    )
}

/// Select a request source without changing capture or finite-attempt policy.
#[allow(clippy::too_many_arguments)]
fn run_selected_attempt(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    request: Option<&PreparedSseRequest>,
    debug_provider_requests: bool,
    cache_diagnostics: CacheDiagnostics,
    provider_attempt: Option<tau_proto::ProviderAttempt>,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    let mut capture = DebugCapture::new(debug_capture_enabled(prompt, debug_provider_requests));
    capture.cache = cache_diagnostic::CacheAttempt::new(
        prompt,
        debug_provider_requests,
        cache_diagnostics,
        provider_attempt,
    )
    .map(Arc::new);
    let outcome = run_attempt_with_capture_and_updates(
        prompt,
        config,
        model,
        request,
        capture.clone(),
        on_update,
        is_canceled,
        network,
    );
    if let Some(cache) = &capture.cache {
        cache.finish(config, &outcome);
    }
    outcome
}

/// Apply the ordinary durable-session debug-capture policy.
fn debug_capture_enabled(
    _prompt: &tau_proto::AgentPromptCreated,
    debug_provider_requests: bool,
) -> bool {
    debug_provider_requests
}

/// Run an attempt with already-selected capture policy and sink.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn run_attempt_with_capture(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    debug_capture: DebugCapture,
    on_update: &mut impl FnMut(AttemptProgressRef<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    run_attempt_with_capture_and_updates(
        prompt,
        config,
        model,
        None,
        debug_capture,
        &mut |update| {
            if let AttemptUpdate::Progress(progress) = update {
                on_update(progress);
            }
        },
        is_canceled,
        network,
    )
}

/// Run an attempt with selected capture policy and synchronous observations.
#[allow(clippy::too_many_arguments)]
fn run_attempt_with_capture_and_updates(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    request: Option<&PreparedSseRequest>,
    debug_capture: DebugCapture,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    let trace_transport = match config.transport {
        Transport::Sse => private_trace::Transport::HttpSse,
        Transport::Websocket => private_trace::Transport::Websocket,
    };
    let mut private_trace = private_trace::AttemptTrace::selected_for_capture(
        private_trace::Backend::PublicResponses,
        trace_transport,
        debug_capture.enabled(),
    );
    let initial = AttemptProgress {
        accounting: Box::default(),
        output_items: Vec::new(),
        response_bytes_received: 0,
        has_timed_semantic_output: false,
    };
    if is_canceled() {
        finish_attempt_timing(
            &mut private_trace,
            &debug_capture,
            prompt,
            config,
            model,
            private_trace::Outcome::Canceled,
            None,
        );
        return AttemptOutcome::Canceled { progress: initial };
    }
    let body = match select_request(prompt, config, model, request) {
        Ok(body) => body,
        Err(error) => {
            debug_capture.submit_error(prompt, config, model, &error, &initial);
            finish_attempt_timing(
                &mut private_trace,
                &debug_capture,
                prompt,
                config,
                model,
                private_trace::Outcome::Failed,
                None,
            );
            return terminal(error, initial);
        }
    };
    if let Some(trace) = private_trace.as_mut() {
        trace.lowering_finished();
    }
    let runtime = match path_tokio_runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            debug_capture.submit_error(prompt, config, model, &Error::StreamFailure, &initial);
            finish_attempt_timing(
                &mut private_trace,
                &debug_capture,
                prompt,
                config,
                model,
                private_trace::Outcome::Failed,
                None,
            );
            return terminal(Error::StreamFailure, initial);
        }
    };
    let result = runtime.block_on(stream(
        prompt,
        config,
        model,
        &body,
        debug_capture.clone(),
        on_update,
        is_canceled,
        network,
        &mut private_trace,
    ));
    let outcome = match result {
        Ok(mut state) if state.terminal.is_some() => {
            let stop_reason = match state.terminal.expect("guarded terminal state") {
                TerminalKind::MaxOutputTokens => ProviderStopReason::Length,
                TerminalKind::NonRetryableIncomplete(_) => ProviderStopReason::Error,
                TerminalKind::Completed
                    if state
                        .items
                        .iter()
                        .any(|slot| matches!(slot.item, ContextItem::ToolCall(_))) =>
                {
                    ProviderStopReason::ToolCalls
                }
                TerminalKind::Completed => ProviderStopReason::EndTurn,
            };
            if let Some(TerminalKind::NonRetryableIncomplete(reason)) = state.terminal {
                state
                    .debug_capture
                    .submit_response(prompt, config, model, &state, stop_reason);
                let progress = state.progress();
                let (mut output_items, _) = state.take_output_items();
                output_items.retain(|item| matches!(item, ContextItem::Message(_)));
                AttemptOutcome::Terminal(AttemptFailure {
                    message: format!("provider stopped an incomplete response ({reason})"),
                    failure_kind: None,
                    stop_reason: ProviderStopReason::Error,
                    progress,
                    output_items,
                    usage: state.usage,
                    provider_response_id: state.response_id,
                })
            } else if state.has_incomplete_reasoning()
                || (prompt.operation == tau_proto::PromptOperation::StandaloneCompaction
                    && state.observed_forbidden_summary_output)
            {
                let progress = state.progress();
                debug_capture.submit_error(
                    prompt,
                    config,
                    model,
                    &Error::UnsupportedOutput,
                    &progress,
                );
                terminal(Error::UnsupportedOutput, progress)
            } else if !state.has_output_items()
                && stop_reason != ProviderStopReason::Length
                && prompt.operation != tau_proto::PromptOperation::StandaloneCompaction
            {
                let progress = state.progress();
                debug_capture.submit_error(prompt, config, model, &Error::EmptyResponse, &progress);
                terminal(Error::EmptyResponse, progress)
            } else {
                state
                    .debug_capture
                    .submit_response(prompt, config, model, &state, stop_reason);
                let has_timed_semantic_output = state.semantic_progress_revision != 0;
                let (output_items, terminal_display) = state.take_output_items();
                AttemptOutcome::Completed(AttemptSuccess {
                    output_items,
                    stop_reason,
                    usage: state.usage,
                    response_bytes_received: state.bytes,
                    terminal_display,
                    has_timed_semantic_output,
                    provider_response_id: state.response_id,
                })
            }
        }
        Ok(state) => {
            let progress = state.progress();
            debug_capture.submit_error(prompt, config, model, &Error::EmptyResponse, &progress);
            terminal(Error::EmptyResponse, progress)
        }
        Err((Error::Canceled, progress)) => AttemptOutcome::Canceled { progress },
        Err((error, progress)) => {
            debug_capture.submit_error(prompt, config, model, &error, &progress);
            match error.retry() {
                Some(decision) => AttemptOutcome::Retryable {
                    decision,
                    progress,
                    canonical_unauthorized: matches!(error, Error::Http { status: 401, .. }),
                },
                None => terminal(error, progress),
            }
        }
    };
    let trace_outcome = match &outcome {
        AttemptOutcome::Completed(_) => private_trace::Outcome::Completed,
        AttemptOutcome::Canceled { .. } => private_trace::Outcome::Canceled,
        AttemptOutcome::Retryable { .. } => private_trace::Outcome::Retryable,
        AttemptOutcome::Terminal(_) => private_trace::Outcome::Failed,
    };
    let usage = match &outcome {
        AttemptOutcome::Completed(success) => success.usage.as_ref(),
        AttemptOutcome::Terminal(failure) => failure.usage.as_ref(),
        _ => None,
    };
    finish_attempt_timing(
        &mut private_trace,
        &debug_capture,
        prompt,
        config,
        model,
        trace_outcome,
        usage,
    );
    outcome
}

/// Finish the shared scalar observation and submit it under existing capture
/// selection.
fn finish_attempt_timing(
    trace: &mut Option<private_trace::AttemptTrace>,
    debug_capture: &DebugCapture,
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    outcome: private_trace::Outcome,
    usage: Option<&ProviderTokenUsage>,
) {
    if let Some(trace) = trace.take() {
        let timing = trace.finish_with_timing(outcome);
        debug_capture.submit_timing(
            prompt,
            model,
            timing,
            attempt_timing::AttemptFacts {
                max_output_tokens: Some(config.max_output_tokens),
                tool_enabled: Some(!prompt.tools.is_empty()),
                usage: usage.map(attempt_timing::ResponseUsage::from_provider),
                response_mode: Some(match prompt.operation {
                    tau_proto::PromptOperation::Inference => attempt_timing::ResponseMode::Ordinary,
                    tau_proto::PromptOperation::StandaloneCompaction => {
                        attempt_timing::ResponseMode::LocalSummary
                    }
                }),
                ..attempt_timing::AttemptFacts::default()
            },
        );
    }
}

fn terminal(error: Error, progress: AttemptProgress) -> AttemptOutcome {
    let failure_kind = error.failure_kind();
    AttemptOutcome::Terminal(AttemptFailure {
        message: match &error {
            Error::Canceled => "request canceled".to_owned(),
            Error::UnsupportedTool => "Responses supports Function tools only".to_owned(),
            Error::UnsupportedOutput => {
                "Responses supports text, reasoning, and Function output only".to_owned()
            }
            Error::InvalidRequest => "Responses request was invalid".to_owned(),
            Error::RepetitionDetected(repetition) => repetition.to_string(),
            Error::Http { status, .. } => format!("provider returned HTTP {status}"),
            Error::Provider { status, code } => {
                let detail = code.as_deref().map(tau_proto::visible_escape_metadata);
                match (status, detail) {
                    (Some(status), Some(detail)) => {
                        format!("provider returned WebSocket error {status} ({detail})")
                    }
                    (Some(status), None) => format!("provider returned WebSocket error {status}"),
                    (None, Some(detail)) => {
                        format!("provider returned WebSocket error ({detail})")
                    }
                    (None, None) => "provider returned a WebSocket error".to_owned(),
                }
            }
            Error::SseProvider { .. } => "provider returned a Responses stream error".to_owned(),
            _ => "Responses request failed".to_owned(),
        },
        failure_kind,
        stop_reason: if matches!(error, Error::RepetitionDetected(_)) {
            ProviderStopReason::RepetitionDetected
        } else if failure_kind == Some(tau_proto::ProviderFailureKind::ContextWindowExceeded) {
            ProviderStopReason::Error
        } else {
            ProviderStopReason::EndTurn
        },
        progress,
        output_items: Vec::new(),
        usage: None,
        provider_response_id: None,
    })
}

#[derive(Clone, Debug)]
struct Slot {
    /// Provider output index shared by durable and display projections.
    index: u32,
    /// Durable semantic item, or a placeholder before item completion.
    item: ContextItem,
    /// Full display reasoning accumulated for this provider output item.
    reasoning_text: Option<ReasoningTextItem>,
    /// Full reasoning text accumulated independently for each content part.
    reasoning_parts: BTreeMap<ReasoningContentIndex, ReasoningPart>,
    /// Immutable provider item family and reasoning lifecycle phase.
    state: SlotState,
    /// Provider reasoning identity captured when the item was added.
    reasoning_item_id: Option<ReasoningItemId>,
    /// Generation changed whenever cumulative display content is not an append
    /// of the previously accepted content.
    display_generation: DisplayGeneration,
}

/// Validated provider identity for one plain reasoning output item.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ReasoningItemId(
    /// Exact upstream item-id text.
    String,
);

/// Validated provider content index for one plain reasoning part.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ReasoningContentIndex(
    /// Exact upstream nonnegative content index.
    u32,
);

/// Accumulated text and lifecycle phase for one reasoning content part.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ReasoningPart {
    /// Append-only full text observed for this part.
    text: String,
    /// Whether the provider has terminalized this part.
    phase: ReasoningPartPhase,
}

/// Streaming lifecycle for one reasoning content part.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReasoningPartPhase {
    /// More deltas may append while this remains the newest part.
    Streaming,
    /// No more deltas or done events are accepted.
    Done,
}

/// Validated reasoning content and its optional full display projection.
struct PlainReasoning {
    /// Content text keyed by provider content index.
    parts: BTreeMap<ReasoningContentIndex, String>,
    /// Concatenated full reasoning shown under the thinking policy.
    display: Option<ReasoningTextItem>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputItemPhase {
    /// The provider announced an item whose streaming content is incomplete.
    Added,
    /// The provider supplied the authoritative final item shape.
    Completed,
    /// A terminal response array supplied a complete item without streaming.
    TerminalFallback,
    /// An output-limit terminal supplied a validated but potentially truncated
    /// item without complete streaming state.
    IncompleteFallback,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SlotState {
    /// No provider item family has claimed this slot.
    Empty,
    /// Assistant message content owns this slot.
    Message,
    /// Raw arguments are accumulating; the typed value is provisional.
    FunctionCallAdded,
    /// Arguments are sealed, but a full item may still follow.
    FunctionCallArgumentsSealed,
    /// An authoritative item supplied validated arguments.
    FunctionCallCompleted,
    /// A cutoff sealed the item without granting execution authority.
    FunctionCallIncomplete,
    /// Plain reasoning streams display text but lacks durable completion.
    ReasoningAdded,
    /// Plain reasoning has an immutable durable replay authority.
    ReasoningCompleted,
}

fn parse_arguments(raw: &str) -> Result<tau_proto::CborValue, Error> {
    let value = serde_json::from_str::<Value>(raw).map_err(|_| Error::Json)?;
    Ok(tau_proto::json_to_cbor(&value))
}

impl Slot {
    fn new(index: u32) -> Self {
        Self {
            index,
            // The empty slot is not durable provider output, but keeping its
            // placeholder canonical avoids a second invalid opaque-item state.
            item: ContextItem::UnknownProviderItem(
                tau_proto::OpaqueProviderItem::from_raw_json(r#"{"type":"tau_empty_slot"}"#)
                    .expect("static JSON placeholder must be valid"),
            ),
            reasoning_text: None,
            reasoning_parts: BTreeMap::new(),
            state: SlotState::Empty,
            reasoning_item_id: None,
            display_generation: DisplayGeneration::default(),
        }
    }

    fn reasoning_event_id(&self, event: &Value) -> Result<ReasoningItemId, Error> {
        let event_id = event
            .get("item_id")
            .and_then(Value::as_str)
            .map(|id| ReasoningItemId(id.to_owned()))
            .ok_or(Error::UnsupportedOutput)?;
        if self.reasoning_item_id.is_some() && self.reasoning_item_id.as_ref() != Some(&event_id) {
            return Err(Error::UnsupportedOutput);
        }
        Ok(event_id)
    }

    fn append_reasoning_delta(
        &mut self,
        index: ReasoningContentIndex,
        delta: &str,
    ) -> Result<(), Error> {
        let newest = self
            .reasoning_parts
            .last_key_value()
            .map(|(index, _)| *index);
        if let Some(part) = self.reasoning_parts.get_mut(&index) {
            if newest != Some(index) || part.phase == ReasoningPartPhase::Done {
                return Err(Error::UnsupportedOutput);
            }
            part.text.push_str(delta);
        } else {
            if newest.is_some_and(|newest| !(newest < index)) {
                return Err(Error::UnsupportedOutput);
            }
            self.reasoning_parts.insert(
                index,
                ReasoningPart {
                    text: delta.to_owned(),
                    phase: ReasoningPartPhase::Streaming,
                },
            );
        }
        self.reasoning_text
            .get_or_insert_with(|| ReasoningTextItem {
                kind: ReasoningTextKind::Full,
                text: String::new(),
            })
            .text
            .push_str(delta);
        Ok(())
    }

    /// Validate a reasoning delta without changing the accumulated slot.
    fn validate_reasoning_delta(
        &self,
        index: ReasoningContentIndex,
        item_id: &ReasoningItemId,
    ) -> Result<(), Error> {
        if self.state != SlotState::ReasoningAdded
            || self
                .reasoning_item_id
                .as_ref()
                .is_some_and(|known| known != item_id)
        {
            return Err(Error::UnsupportedOutput);
        }
        let newest = self
            .reasoning_parts
            .last_key_value()
            .map(|(index, _)| *index);
        if let Some(part) = self.reasoning_parts.get(&index) {
            if newest != Some(index) || part.phase == ReasoningPartPhase::Done {
                return Err(Error::UnsupportedOutput);
            }
        } else if newest.is_some_and(|newest| !(newest < index)) {
            return Err(Error::UnsupportedOutput);
        }
        Ok(())
    }

    fn complete_reasoning_part(
        &mut self,
        index: ReasoningContentIndex,
        text: &str,
    ) -> Result<(), Error> {
        let newest = self
            .reasoning_parts
            .last_key_value()
            .map(|(index, _)| *index);
        if let Some(part) = self.reasoning_parts.get_mut(&index) {
            if part.phase == ReasoningPartPhase::Done || part.text != text {
                return Err(Error::UnsupportedOutput);
            }
            part.phase = ReasoningPartPhase::Done;
            return Ok(());
        }
        if newest.is_some_and(|newest| !(newest < index)) {
            return Err(Error::UnsupportedOutput);
        }
        self.reasoning_parts.insert(
            index,
            ReasoningPart {
                text: text.to_owned(),
                phase: ReasoningPartPhase::Done,
            },
        );
        if !text.is_empty() {
            self.reasoning_text
                .get_or_insert_with(|| ReasoningTextItem {
                    kind: ReasoningTextKind::Full,
                    text: String::new(),
                })
                .text
                .push_str(text);
        }
        Ok(())
    }

    fn apply_function_call(&mut self, item: &Value, phase: OutputItemPhase) -> Result<bool, Error> {
        use SlotState::{
            Empty, FunctionCallAdded, FunctionCallArgumentsSealed, FunctionCallCompleted,
            FunctionCallIncomplete,
        };

        let state = match (self.state, phase) {
            (Empty, OutputItemPhase::Added) => FunctionCallAdded,
            (Empty, OutputItemPhase::IncompleteFallback) => FunctionCallIncomplete,
            (
                Empty | FunctionCallAdded | FunctionCallArgumentsSealed,
                OutputItemPhase::Completed,
            ) if item["status"] == "incomplete" => FunctionCallIncomplete,
            (Empty, OutputItemPhase::TerminalFallback) if item["status"] == "incomplete" => {
                return Err(Error::UnsupportedOutput);
            }
            (
                Empty | FunctionCallAdded | FunctionCallArgumentsSealed,
                OutputItemPhase::Completed,
            )
            | (Empty, OutputItemPhase::TerminalFallback) => FunctionCallCompleted,
            _ => return Err(Error::UnsupportedOutput),
        };
        let raw = match item.get("arguments") {
            Some(Value::String(raw)) => raw.as_str(),
            None if state != FunctionCallCompleted => "",
            _ => return Err(Error::UnsupportedOutput),
        };
        let arguments = match state {
            FunctionCallAdded => tau_proto::CborValue::Null,
            FunctionCallIncomplete => parse_arguments(raw).unwrap_or(tau_proto::CborValue::Null),
            _ => parse_arguments(raw)?,
        };
        let call_id = item["call_id"].as_str().ok_or(Error::InvalidRequest)?;
        let name = item["name"].as_str().ok_or(Error::InvalidRequest)?;
        let call = ToolCallItem {
            call_id: tau_proto::ToolCallId::new(call_id),
            name: tau_proto::ToolName::try_new(name.to_owned()).ok_or(Error::InvalidRequest)?,
            tool_type: ToolType::Function,
            arguments,
            raw_arguments_json: Some(raw.to_owned()),
            responses_envelope: Some(ResponsesToolCallEnvelope {
                item_id: item["id"].as_str().map(ToOwned::to_owned),
                status: item["status"].as_str().map(ToOwned::to_owned),
                extra_fields: tool_call_extra_fields(item),
            }),
        };
        let changed = match &self.item {
            ContextItem::ToolCall(previous) => {
                previous.name != call.name || previous.raw_arguments_json != call.raw_arguments_json
            }
            _ => true,
        };
        let qualifies = changed && (!call.name.as_str().is_empty() || !raw.is_empty());
        self.item = ContextItem::ToolCall(call);
        self.state = state;
        Ok(qualifies)
    }

    fn finish_arguments(&mut self, arguments: &str) -> Result<bool, Error> {
        let ContextItem::ToolCall(call) = &mut self.item else {
            return Err(Error::UnsupportedOutput);
        };
        let changed = call.raw_arguments_json.as_deref() != Some(arguments);
        match self.state {
            SlotState::FunctionCallAdded => {
                call.arguments = parse_arguments(arguments)?;
                if changed {
                    call.raw_arguments_json = Some(arguments.to_owned());
                }
                self.state = SlotState::FunctionCallArgumentsSealed;
                Ok(changed)
            }
            SlotState::FunctionCallArgumentsSealed | SlotState::FunctionCallCompleted
                if !changed =>
            {
                Ok(false)
            }
            _ => Err(Error::UnsupportedOutput),
        }
    }

    /// Some streams omit both done events. Parse their accumulated bytes once
    /// before a successful terminal can expose a dispatchable call.
    fn finalize_for_execution(&mut self) -> Result<(), Error> {
        match self.state {
            SlotState::FunctionCallIncomplete => return Err(Error::UnsupportedOutput),
            SlotState::FunctionCallAdded => {
                let ContextItem::ToolCall(call) = &mut self.item else {
                    return Err(Error::UnsupportedOutput);
                };
                call.arguments = parse_arguments(
                    call.raw_arguments_json
                        .as_deref()
                        .ok_or(Error::UnsupportedOutput)?,
                )?;
                self.state = SlotState::FunctionCallArgumentsSealed;
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_item(
        &mut self,
        item: &Value,
        phase: OutputItemPhase,
        raw_json: Option<&str>,
    ) -> Result<bool, Error> {
        let qualifying_progress = match item["type"].as_str().unwrap_or("") {
            "message" if item["role"].as_str() == Some("assistant") => {
                if !matches!(self.state, SlotState::Empty | SlotState::Message) {
                    return Err(Error::UnsupportedOutput);
                }
                if !is_text_assistant_message(item) {
                    return Err(Error::UnsupportedOutput);
                }
                let mut message = MessageItem {
                    provider_content: Vec::new(),
                    role: ContextRole::Assistant,
                    content: Vec::new(),
                    phase: None,
                    responses_raw_json: Some(
                        raw_json.map_or_else(|| item.to_string(), ToOwned::to_owned),
                    ),
                };
                if let Some(parts) = item["content"].as_array() {
                    for part in parts {
                        if matches!(part["type"].as_str(), Some("output_text") | Some("text"))
                            && let Some(text) = part["text"].as_str()
                        {
                            append_text(&mut message, text);
                        }
                    }
                }
                let changed = match &self.item {
                    ContextItem::Message(previous) => previous.content != message.content,
                    _ => true,
                };
                let qualifies = changed
                    && message
                        .content
                        .iter()
                        .any(|part| matches!(part, ContentPart::Text { text } if !text.is_empty()));
                self.item = ContextItem::Message(message);
                self.state = SlotState::Message;
                qualifies
            }
            "function_call" => self.apply_function_call(item, phase)?,
            "reasoning" => {
                if phase != OutputItemPhase::Added && raw_json.is_none() {
                    return Err(Error::UnsupportedOutput);
                }
                match phase {
                    OutputItemPhase::Added if self.state != SlotState::Empty => {
                        return Err(Error::UnsupportedOutput);
                    }
                    OutputItemPhase::Completed if self.state != SlotState::ReasoningAdded => {
                        return Err(Error::UnsupportedOutput);
                    }
                    OutputItemPhase::TerminalFallback | OutputItemPhase::IncompleteFallback
                        if self.state != SlotState::Empty =>
                    {
                        return Err(Error::UnsupportedOutput);
                    }
                    OutputItemPhase::Added
                    | OutputItemPhase::Completed
                    | OutputItemPhase::TerminalFallback
                    | OutputItemPhase::IncompleteFallback => {}
                }
                let item_id = reasoning_item_id(item)?;
                if self.reasoning_item_id.is_some() && self.reasoning_item_id != item_id {
                    return Err(Error::UnsupportedOutput);
                }
                let final_reasoning = validated_reasoning(item, phase)?;
                if phase == OutputItemPhase::Completed {
                    for (index, part) in &self.reasoning_parts {
                        if final_reasoning.parts.get(index) != Some(&part.text) {
                            return Err(Error::UnsupportedOutput);
                        }
                    }
                }
                self.reasoning_item_id = item_id;
                let part_phase = if phase == OutputItemPhase::Added {
                    ReasoningPartPhase::Streaming
                } else {
                    ReasoningPartPhase::Done
                };
                self.reasoning_parts = final_reasoning
                    .parts
                    .into_iter()
                    .map(|(index, text)| {
                        (
                            index,
                            ReasoningPart {
                                text,
                                phase: part_phase,
                            },
                        )
                    })
                    .collect();
                self.reasoning_text = final_reasoning.display;
                if matches!(
                    phase,
                    OutputItemPhase::Completed
                        | OutputItemPhase::TerminalFallback
                        | OutputItemPhase::IncompleteFallback
                ) {
                    let raw_json = raw_json
                        .expect("completed reasoning raw JSON checked above")
                        .to_owned();
                    self.item = ContextItem::Reasoning(
                        tau_proto::OpaqueProviderItem::try_new(
                            tau_proto::json_to_cbor(item),
                            raw_json,
                        )
                        .map_err(|_| Error::UnsupportedOutput)?,
                    );
                    self.state = SlotState::ReasoningCompleted;
                } else {
                    self.state = SlotState::ReasoningAdded;
                }
                matches!(
                    phase,
                    OutputItemPhase::Completed
                        | OutputItemPhase::TerminalFallback
                        | OutputItemPhase::IncompleteFallback
                ) || self
                    .reasoning_text
                    .as_ref()
                    .is_some_and(|reasoning| !reasoning.text.is_empty())
            }
            "message" | "custom_tool_call" | "web_search_call" | "compaction" => {
                return Err(Error::UnsupportedOutput);
            }
            _ => false,
        };
        Ok(qualifying_progress)
    }
}

/// Project the exact guard channel and cumulative text for one semantic slot.
fn slot_repetition_text(slot: &Slot) -> (StreamRepetitionKey, String) {
    let output_index = usize::try_from(slot.index).unwrap_or(usize::MAX);
    match &slot.item {
        ContextItem::Message(message) => (
            StreamRepetitionKey::AssistantText { output_index },
            message
                .content
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect(),
        ),
        ContextItem::ToolCall(call) => (
            StreamRepetitionKey::FunctionCallArguments { output_index },
            call.raw_arguments_json.clone().unwrap_or_default(),
        ),
        _ if matches!(
            slot.state,
            SlotState::ReasoningAdded | SlotState::ReasoningCompleted
        ) =>
        {
            (
                StreamRepetitionKey::ReasoningText { output_index },
                slot.reasoning_text
                    .as_ref()
                    .map(|reasoning| reasoning.text.clone())
                    .unwrap_or_default(),
            )
        }
        _ => (
            StreamRepetitionKey::AssistantText { output_index },
            String::new(),
        ),
    }
}

#[derive(Debug, Default)]
struct State {
    /// Scalar observations independent of validated terminal output and
    /// identity.
    accounting: ResponseAccounting,
    /// Sticky forbidden-output evidence for local summaries, independent of
    /// authoritative terminal slot replacement. Ordinary inference ignores
    /// this policy fact.
    observed_forbidden_summary_output: bool,
    /// Per-attempt bounded diagnostics for ignored provider additions.
    unknown: tau_provider::unknown_diagnostics::UnknownDiagnostics,
    /// Selected adapters require canonical completion rather than the legacy
    /// done alias; generic Responses preserves its existing acceptance.
    require_response_completed: bool,
    /// Exact adapter-owned limit reasons with nonretryable partial-prose
    /// policy.
    non_retryable_incomplete_reasons: &'static [&'static str],
    /// Provider-indexed slots in ascending provider output order.
    ///
    /// Plain reasoning may populate display text before an opaque durable item
    /// exists. Only a validated completed item turns that pending slot into the
    /// ordered full-display/durable pair returned by [`Self::output_items`].
    /// Terminalization rejects any remaining pending slot.
    items: Vec<Slot>,
    bytes: u64,
    /// Validated provider terminal accepted by the shared transport parser.
    terminal: Option<TerminalKind>,
    usage: Option<ProviderTokenUsage>,
    response_id: Option<String>,
    /// Monotonic revision advanced only by qualifying semantic observations.
    semantic_progress_revision: u64,
    /// Exact bounded repetition state shared by both transport parsers for this
    /// finite attempt.
    repetition_guard: StreamRepetitionGuard,
    /// Private bounded capture state, inactive unless diagnostics are enabled.
    debug_capture: DebugCapture,
}

/// Canonical successful terminal classification retained by the assembler.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalKind {
    /// Provider completed the response normally.
    Completed,
    /// Provider exhausted the configured output-token budget.
    MaxOutputTokens,
    /// Exact adapter-selected limit; retain prose/accounting but never tools.
    NonRetryableIncomplete(&'static str),
}

impl State {
    fn has_output_items(&self) -> bool {
        self.items.iter().any(|slot| {
            slot.reasoning_text
                .as_ref()
                .is_some_and(|reasoning| !reasoning.text.is_empty())
                || !matches!(slot.item, ContextItem::UnknownProviderItem(_))
        })
    }

    #[cfg(test)]
    fn output_items(&self) -> Vec<ContextItem> {
        self.items
            .iter()
            .flat_map(|slot| {
                let reasoning_text = matches!(slot.item, ContextItem::Reasoning(_))
                    .then(|| slot.reasoning_text.as_ref())
                    .flatten()
                    .filter(|item| !item.text.is_empty())
                    .cloned()
                    .map(ContextItem::ReasoningText);
                reasoning_text.into_iter().chain(
                    (!matches!(slot.item, ContextItem::UnknownProviderItem(_)))
                        .then(|| slot.item.clone()),
                )
            })
            .collect()
    }

    /// Move the terminal durable projection while retaining only display
    /// indices.
    fn take_output_items(&mut self) -> (Vec<ContextItem>, Vec<TerminalDisplayItem>) {
        #[cfg(test)]
        PROGRESS_MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
        let mut output_items = Vec::new();
        let mut terminal_display = Vec::new();
        for slot in std::mem::take(&mut self.items) {
            if let Some(reasoning) = slot
                .reasoning_text
                .filter(|reasoning| !reasoning.text.is_empty())
            {
                terminal_display.push(TerminalDisplayItem {
                    item_position: output_items.len(),
                    output_index: slot.index,
                    display_generation: slot.display_generation,
                });
                output_items.push(ContextItem::ReasoningText(reasoning));
            }
            if !matches!(slot.item, ContextItem::UnknownProviderItem(_)) {
                if matches!(slot.item, ContextItem::Message(_)) {
                    terminal_display.push(TerminalDisplayItem {
                        item_position: output_items.len(),
                        output_index: slot.index,
                        display_generation: slot.display_generation,
                    });
                }
                output_items.push(slot.item);
            }
        }
        (output_items, terminal_display)
    }

    fn progress(&self) -> AttemptProgress {
        AttemptProgress {
            accounting: Box::new(self.accounting.clone()),
            output_items: self.progress_items(),
            response_bytes_received: self.bytes,
            has_timed_semantic_output: self.semantic_progress_revision != 0,
        }
    }

    /// Materialize the contiguous output slots safe for transient display.
    fn progress_items(&self) -> Vec<AttemptOutputItem> {
        #[cfg(test)]
        PROGRESS_MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
        self.contiguous_slots()
            .flat_map(|slot| {
                let reasoning_text = slot
                    .reasoning_text
                    .as_ref()
                    .filter(|item| !item.text.is_empty())
                    .cloned()
                    .map(|item| AttemptOutputItem {
                        output_index: slot.index,
                        item: ContextItem::ReasoningText(item),
                        display_generation: slot.display_generation,
                    });
                reasoning_text.into_iter().chain(
                    (!matches!(slot.item, ContextItem::UnknownProviderItem(_))).then(|| {
                        AttemptOutputItem {
                            output_index: slot.index,
                            item: slot.item.clone(),
                            display_generation: slot.display_generation,
                        }
                    }),
                )
            })
            .collect()
    }

    /// Visit the contiguous display prefix without cloning typed items.
    fn visit_display_output(&self, visit: &mut impl FnMut(DisplayOutput<'_>)) {
        for slot in self.contiguous_slots() {
            if let Some(reasoning) = slot
                .reasoning_text
                .as_ref()
                .filter(|reasoning| !reasoning.text.is_empty())
            {
                visit(DisplayOutput {
                    output_index: slot.index,
                    kind: DisplayOutputKind::Reasoning,
                    text: &reasoning.text,
                    generation: slot.display_generation,
                });
            }
            if let ContextItem::Message(message) = &slot.item {
                for part in &message.content {
                    if let ContentPart::Text { text } = part
                        && !text.is_empty()
                    {
                        visit(DisplayOutput {
                            output_index: slot.index,
                            kind: DisplayOutputKind::Message,
                            text,
                            generation: slot.display_generation,
                        });
                    }
                }
            }
        }
    }

    /// Borrow parser state for one synchronous extension sampling callback.
    fn progress_view(&self) -> AttemptProgressRef<'_> {
        AttemptProgressRef { state: self }
    }

    fn has_incomplete_reasoning(&self) -> bool {
        self.items
            .iter()
            .any(|slot| slot.state == SlotState::ReasoningAdded)
    }

    /// Returns only the contiguous output-index prefix safe to project before
    /// terminal validation.
    fn contiguous_slots(&self) -> impl Iterator<Item = &Slot> {
        self.items
            .iter()
            .zip(0_u32..)
            .take_while(|(slot, index)| slot.index == *index)
            .map(|(slot, _)| slot)
    }

    /// Rejects a completed response that leaves any provider output index
    /// unrepresented.
    fn validate_contiguous_output_indices(&self) -> Result<(), Error> {
        if self
            .items
            .iter()
            .zip(0_u32..)
            .any(|(slot, index)| slot.index != index)
        {
            return Err(Error::UnsupportedOutput);
        }
        Ok(())
    }

    /// Marks this stream terminal only after its output indices form a complete
    /// provider-defined sequence.
    fn terminalize(&mut self, terminal: TerminalKind) -> Result<(), Error> {
        self.validate_contiguous_output_indices()?;
        if terminal == TerminalKind::Completed {
            for slot in &mut self.items {
                slot.finalize_for_execution()?;
            }
        }
        self.terminal = Some(terminal);
        Ok(())
    }

    /// Find or create one non-empty output slot in provider-index order.
    fn slot_mut(&mut self, index: u32) -> &mut Slot {
        if let Some(position) = self.items.iter().position(|slot| slot.index == index) {
            return &mut self.items[position];
        }
        let position = self.items.partition_point(|slot| slot.index < index);
        self.items.insert(position, Slot::new(index));
        &mut self.items[position]
    }

    fn apply_item_at(
        &mut self,
        index: u32,
        item: &Value,
        phase: OutputItemPhase,
        raw_json: Option<&str>,
    ) -> Result<bool, Error> {
        self.observe_item(item);
        self.update_slot(index, |slot| slot.apply_item(item, phase, raw_json))
    }

    /// Observe only item/part kinds and extra keys; never payload values.
    fn observe_item(&mut self, item: &Value) {
        self.observed_forbidden_summary_output |= item["type"].as_str() == Some("function_call")
            || tau_provider::local_summary_compaction::reasoning_has_refusal(item);
        if !known_output_item(item) {
            self.unknown
                .observe("responses.output_item", item["type"].as_str());
            return;
        }
        self.unknown.fields(
            "responses.item",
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
            ],
        );
        for field in ["content", "summary"] {
            if let Some(parts) = item[field].as_array() {
                for part in parts {
                    if !matches!(
                        part["type"].as_str(),
                        Some(
                            "output_text" | "text" | "refusal" | "reasoning_text" | "summary_text"
                        )
                    ) {
                        self.unknown
                            .observe("responses.content_part", part["type"].as_str());
                    }
                    self.unknown.fields(
                        "responses.part",
                        part,
                        &["type", "text", "annotations", "logprobs", "refusal"],
                    );
                }
            }
        }
    }

    /// Reject a candidate before it replaces any semantic slot state.
    fn validate_repetition(
        &mut self,
        previous: Option<&Slot>,
        candidate: &Slot,
    ) -> Result<(), Error> {
        let (key, candidate_text) = slot_repetition_text(candidate);
        let previous_text = previous
            .and_then(|slot| {
                let (previous_key, text) = slot_repetition_text(slot);
                (previous_key == key).then_some(text)
            })
            .unwrap_or_default();
        let repetition = if matches!(candidate.item, ContextItem::ToolCall(_)) {
            self.repetition_guard.replace_tail(key, &candidate_text)
        } else if candidate_text.starts_with(&previous_text) {
            self.repetition_guard
                .push_delta(key, &candidate_text[previous_text.len()..])
        } else {
            self.repetition_guard.replace_tail(key, &candidate_text)
        };
        repetition.map_or(Ok(()), |repetition| {
            Err(Error::RepetitionDetected(repetition))
        })
    }

    /// Validate and atomically update one existing slot.
    fn update_existing_slot(
        &mut self,
        index: u32,
        update: impl FnOnce(&mut Slot) -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        if !self.items.iter().any(|slot| slot.index == index) {
            return Err(Error::UnsupportedOutput);
        }
        self.update_slot(index, update)
    }

    /// Validate and atomically update one slot, creating it when absent.
    fn update_slot(
        &mut self,
        index: u32,
        update: impl FnOnce(&mut Slot) -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        if !(index < MAX_OUTPUT_ITEMS) {
            return Err(Error::UnsupportedOutput);
        }
        let previous = self.items.iter().find(|slot| slot.index == index).cloned();
        let mut candidate = previous.clone().unwrap_or_else(|| Slot::new(index));
        let qualifying_progress = update(&mut candidate)?;
        update_display_generation(previous.as_ref(), &mut candidate);
        self.validate_repetition(previous.as_ref(), &candidate)?;
        if let Some(slot) = self.items.iter_mut().find(|slot| slot.index == index) {
            *slot = candidate;
        } else {
            let position = self
                .items
                .partition_point(|existing| existing.index < index);
            self.items.insert(position, candidate);
        }
        Ok(qualifying_progress)
    }

    /// Reject one delta before appending it to the selected semantic channel.
    fn guard_delta(&mut self, key: StreamRepetitionKey, delta: &str) -> Result<(), Error> {
        self.repetition_guard
            .push_delta(key, delta)
            .map_or(Ok(()), |repetition| {
                Err(Error::RepetitionDetected(repetition))
            })
    }

    /// Validate, guard, and append a message delta without copying its prefix.
    fn append_message_delta(&mut self, index: u32, delta: &str) -> Result<bool, Error> {
        if !(index < MAX_OUTPUT_ITEMS) {
            return Err(Error::UnsupportedOutput);
        }
        if delta.is_empty() {
            return Ok(false);
        }
        if self
            .items
            .iter()
            .find(|slot| slot.index == index)
            .is_some_and(|slot| !matches!(slot.state, SlotState::Empty | SlotState::Message))
        {
            return Err(Error::UnsupportedOutput);
        }
        self.guard_delta(
            StreamRepetitionKey::AssistantText {
                output_index: usize::try_from(index).unwrap_or(usize::MAX),
            },
            delta,
        )?;
        let slot = self.slot_mut(index);
        match &mut slot.item {
            ContextItem::Message(message) => append_text(message, delta),
            _ => {
                slot.item = message_item(delta);
                slot.state = SlotState::Message;
            }
        }
        Ok(true)
    }

    /// Validate, guard, and append a Function argument delta without copying
    /// it.
    fn append_function_arguments_delta(&mut self, index: u32, delta: &str) -> Result<bool, Error> {
        let Some(slot) = self.items.iter().find(|slot| slot.index == index) else {
            return Err(Error::UnsupportedOutput);
        };
        if slot.state != SlotState::FunctionCallAdded
            || !matches!(slot.item, ContextItem::ToolCall(_))
        {
            return Err(Error::UnsupportedOutput);
        }
        self.guard_delta(
            StreamRepetitionKey::FunctionCallArguments {
                output_index: usize::try_from(index).unwrap_or(usize::MAX),
            },
            delta,
        )?;
        let slot = self
            .items
            .iter_mut()
            .find(|slot| slot.index == index)
            .ok_or(Error::UnsupportedOutput)?;
        let ContextItem::ToolCall(call) = &mut slot.item else {
            return Err(Error::UnsupportedOutput);
        };
        call.raw_arguments_json
            .get_or_insert_with(String::new)
            .push_str(delta);
        Ok(!delta.is_empty())
    }

    /// Validate, guard, and append a reasoning delta without copying its
    /// prefix.
    fn append_reasoning_delta(
        &mut self,
        index: u32,
        content_index: ReasoningContentIndex,
        event: &Value,
        delta: &str,
    ) -> Result<bool, Error> {
        let item_id = {
            let slot = self
                .items
                .iter()
                .find(|slot| slot.index == index)
                .ok_or(Error::UnsupportedOutput)?;
            let item_id = slot.reasoning_event_id(event)?;
            slot.validate_reasoning_delta(content_index, &item_id)?;
            item_id
        };
        self.guard_delta(
            StreamRepetitionKey::ReasoningText {
                output_index: usize::try_from(index).unwrap_or(usize::MAX),
            },
            delta,
        )?;
        let slot = self
            .items
            .iter_mut()
            .find(|slot| slot.index == index)
            .ok_or(Error::UnsupportedOutput)?;
        slot.append_reasoning_delta(content_index, delta)?;
        slot.reasoning_item_id = Some(item_id);
        Ok(!delta.is_empty())
    }

    fn apply_event(&mut self, data: &str) -> Result<bool, Error> {
        let decoded = decoded_event::DecodedEvent::decode(data).map_err(|_| Error::Json)?;
        self.observe_accounting(decoded.value());
        if self
            .non_retryable_incomplete_reason(decoded.value())
            .is_none()
            && let Some(error) = sse_provider_terminal_error(decoded.value())
        {
            return Err(error);
        }
        self.apply_decoded_event(&decoded, data)
    }

    /// Retain response-local scalar evidence without accepting semantic output.
    fn observe_accounting(&mut self, event: &Value) {
        // Observe scalar evidence before terminal classification or output
        // validation can reject the envelope. This grants no output authority.
        if matches!(
            event["type"].as_str(),
            Some(
                "response.created"
                    | "response.in_progress"
                    | "response.completed"
                    | "response.done"
                    | "response.failed"
                    | "response.incomplete"
            )
        ) && let Some(response) = event.get("response")
        {
            if let Some(id) = response.get("id") {
                self.accounting.provider_response_id = id.as_str().map(ToOwned::to_owned);
            }
            if let Some(usage) = response.get("usage") {
                self.accounting.usage = parse_usage(Some(usage));
            }
        }
    }

    /// Match only exact response.incomplete reasons selected by the adapter.
    fn non_retryable_incomplete_reason(&self, event: &Value) -> Option<&'static str> {
        if event["type"].as_str() != Some("response.incomplete") {
            return None;
        }
        let reason = incomplete_reason(event)?;
        self.non_retryable_incomplete_reasons
            .iter()
            .copied()
            .find(|candidate| *candidate == reason)
    }

    /// Apply one event already decoded by its transport owner.
    fn apply_decoded_event(
        &mut self,
        decoded: &decoded_event::DecodedEvent<'_>,
        data: &str,
    ) -> Result<bool, Error> {
        let event = decoded.value();
        self.observe_accounting(event);
        // Content-part notifications are otherwise compatibility-only events.
        // Preserve known refusal evidence before a clean terminal can replace
        // the provisional output. Unknown additions remain compatible.
        self.observed_forbidden_summary_output |= matches!(
            event["type"].as_str(),
            Some("response.content_part.added" | "response.content_part.done")
        ) && event["part"]["type"].as_str()
            == Some("refusal");
        self.unknown.fields(
            "responses.event",
            event,
            &[
                "type",
                "sequence_number",
                "response",
                "output",
                "item",
                "output_index",
                "item_id",
                "content_index",
                "summary_index",
                "delta",
                "text",
                "arguments",
                "part",
                "error",
                "code",
                "message",
                "status",
            ],
        );
        self.unknown.fields(
            "responses.response",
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
            ],
        );
        self.debug_capture.record_event(event, data);
        if self.require_response_completed && event["type"].as_str() == Some("response.done") {
            return Err(Error::UnsupportedOutput);
        }
        let qualifying_progress = match event["type"].as_str().unwrap_or("") {
            "response.output_item.added" => {
                let index = output_index(event)?;
                if let Some(item) = event.get("item") {
                    self.apply_item_at(index, item, OutputItemPhase::Added, decoded.raw_item())?
                } else {
                    false
                }
            }
            "response.output_item.done" => {
                let index = output_index(event)?;
                if let Some(item) = event.get("item") {
                    self.apply_item_at(index, item, OutputItemPhase::Completed, decoded.raw_item())?
                } else {
                    false
                }
            }
            "response.output_text.delta" | "response.content_part.delta" => {
                let index = output_index(event)?;
                let delta = event["delta"].as_str().unwrap_or("");
                self.append_message_delta(index, delta)?
            }
            "response.output_text.done" => {
                let index = output_index(event)?;
                let text = event["text"].as_str().ok_or(Error::UnsupportedOutput)?;
                self.update_slot(index, |slot| {
                    if !matches!(slot.state, SlotState::Empty | SlotState::Message) {
                        return Err(Error::UnsupportedOutput);
                    }
                    let qualifying_progress = !text.is_empty()
                        && !matches!(&slot.item, ContextItem::Message(message)
                            if message.content.as_slice()
                                == [ContentPart::Text { text: text.to_owned() }]);
                    slot.item = message_item(text);
                    slot.state = SlotState::Message;
                    Ok(qualifying_progress)
                })?
            }
            "response.function_call_arguments.delta" => {
                let index = output_index(event)?;
                let delta = event["delta"].as_str().ok_or(Error::UnsupportedOutput)?;
                self.append_function_arguments_delta(index, delta)?
            }
            "response.function_call_arguments.done" => {
                let index = output_index(event)?;
                let arguments = event["arguments"]
                    .as_str()
                    .ok_or(Error::UnsupportedOutput)?;
                self.update_existing_slot(index, |slot| slot.finish_arguments(arguments))?
            }
            "response.reasoning_text.delta" => {
                let index = output_index(event)?;
                let content_index = reasoning_content_index(event)?;
                let delta = event["delta"].as_str().ok_or(Error::UnsupportedOutput)?;
                self.append_reasoning_delta(index, content_index, event, delta)?
            }
            "response.reasoning_text.done" => {
                let index = output_index(event)?;
                let content_index = reasoning_content_index(event)?;
                let text = event["text"].as_str().ok_or(Error::UnsupportedOutput)?;
                self.update_existing_slot(index, |slot| {
                    if slot.state != SlotState::ReasoningAdded {
                        return Err(Error::UnsupportedOutput);
                    }
                    let item_id = slot.reasoning_event_id(event)?;
                    let has_text = slot
                        .reasoning_parts
                        .get(&content_index)
                        .is_some_and(|part| !part.text.is_empty());
                    slot.complete_reasoning_part(content_index, text)?;
                    slot.reasoning_item_id = Some(item_id);
                    Ok(!has_text && !text.is_empty())
                })?
            }
            "response.completed" | "response.done" | "response.incomplete"
                if event["type"].as_str() != Some("response.incomplete")
                    || incomplete_reason(event) == Some("max_output_tokens")
                    || self.non_retryable_incomplete_reason(event).is_some() =>
            {
                let terminal = if let Some(reason) = self.non_retryable_incomplete_reason(event) {
                    TerminalKind::NonRetryableIncomplete(reason)
                } else if event["type"].as_str() == Some("response.incomplete") {
                    TerminalKind::MaxOutputTokens
                } else {
                    TerminalKind::Completed
                };
                let response = event.get("response").unwrap_or(event);
                let response_id = response
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                if let Some(cache) = &self.debug_capture.cache {
                    cache.record_usage(response.get("usage"));
                }
                let usage = parse_usage(response.get("usage"));
                let mut replacement = None;
                let mut terminal_qualifies = false;
                if let Some(output) = response.get("output") {
                    let output = output.as_array().ok_or(Error::UnsupportedOutput)?;
                    if !(output.len() <= MAX_OUTPUT_ITEMS as usize) {
                        return Err(Error::UnsupportedOutput);
                    }
                    let raw_output = decoded.raw_output_items().map_err(|()| Error::Json)?;
                    let mut terminal_items = Vec::with_capacity(output.len());
                    for (position, item) in output.iter().enumerate() {
                        self.observe_item(item);
                        let index =
                            u32::try_from(position).map_err(|_| Error::UnsupportedOutput)?;
                        let mut slot = Slot::new(index);
                        let phase = if terminal != TerminalKind::Completed {
                            OutputItemPhase::IncompleteFallback
                        } else {
                            OutputItemPhase::TerminalFallback
                        };
                        terminal_qualifies |= slot.apply_item(
                            item,
                            phase,
                            raw_output
                                .as_ref()
                                .and_then(|items| items.get(position))
                                .copied(),
                        )?;
                        update_display_generation(
                            self.items.iter().find(|previous| previous.index == index),
                            &mut slot,
                        );
                        terminal_items.push(slot);
                    }
                    let reasoning_disagrees = self.items.iter().any(|slot| {
                        matches!(
                            slot.state,
                            SlotState::ReasoningAdded | SlotState::ReasoningCompleted
                        ) && !terminal_items.iter().any(|terminal_slot| {
                            terminal_slot.index == slot.index
                                && reasoning_slots_agree(slot, terminal_slot)
                        })
                    });
                    if reasoning_disagrees {
                        return Err(Error::UnsupportedOutput);
                    }
                    for candidate in &terminal_items {
                        let previous = self
                            .items
                            .iter()
                            .find(|slot| slot.index == candidate.index)
                            .cloned();
                        self.validate_repetition(previous.as_ref(), candidate)?;
                    }
                    replacement = Some(terminal_items);
                }
                if let Some(items) = replacement {
                    self.items = items;
                }
                self.response_id = response_id;
                self.usage = usage;
                self.terminalize(terminal)?;
                terminal_qualifies && self.semantic_progress_revision == 0
            }
            "response.failed" | "response.incomplete" | "error" => {
                return Err(Error::StreamFailure);
            }
            "response.created" | "response.in_progress" | "response.queued" => false,
            _ => {
                self.unknown
                    .observe("responses.event_type", event["type"].as_str());
                false
            }
        };
        let previous_revision = self.semantic_progress_revision;
        if qualifying_progress {
            self.semantic_progress_revision = self.semantic_progress_revision.saturating_add(1);
        }
        Ok(previous_revision < self.semantic_progress_revision)
    }
}

/// Borrow the single cumulative display channel owned by a slot.
fn slot_display_text(slot: &Slot) -> Option<(DisplayOutputKind, &str)> {
    if let Some(reasoning) = slot
        .reasoning_text
        .as_ref()
        .filter(|reasoning| !reasoning.text.is_empty())
    {
        return Some((DisplayOutputKind::Reasoning, &reasoning.text));
    }
    let ContextItem::Message(message) = &slot.item else {
        return None;
    };
    message.content.iter().find_map(|part| match part {
        ContentPart::Text { text } if !text.is_empty() => {
            Some((DisplayOutputKind::Message, text.as_str()))
        }
        _ => None,
    })
}

/// Carry forward the previous generation and renew it for a non-append display
/// replacement.
fn update_display_generation(previous: Option<&Slot>, candidate: &mut Slot) {
    let Some(previous) = previous else {
        return;
    };
    candidate.display_generation = previous.display_generation;
    let previous_display = slot_display_text(previous);
    let candidate_display = slot_display_text(candidate);
    if matches!((previous_display, candidate_display), (Some(_), None))
        || matches!(
            (previous_display, candidate_display),
            (Some((previous_kind, previous_text)), Some((kind, text)))
                if previous_kind != kind || !text.starts_with(previous_text)
        )
    {
        candidate.display_generation = candidate.display_generation.next();
    }
}

/// Returns the canonical incomplete reason from its exact Responses envelope.
fn incomplete_reason(event: &Value) -> Option<&str> {
    event
        .pointer("/response/incomplete_details/reason")
        .and_then(Value::as_str)
}

#[allow(clippy::too_many_arguments)]
async fn stream(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    body: &AttemptRequest<'_>,
    debug_capture: DebugCapture,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    private_trace: &mut Option<private_trace::AttemptTrace>,
) -> Result<State, (Error, AttemptProgress)> {
    match config.transport {
        Transport::Sse => {
            stream_sse(
                prompt,
                config,
                model,
                body,
                debug_capture,
                on_update,
                is_canceled,
                network,
                private_trace,
            )
            .await
        }
        Transport::Websocket => {
            let AttemptRequest::Standard(body) = body else {
                return Err((Error::InvalidRequest, State::default().progress()));
            };
            websocket::stream(
                prompt,
                config,
                model,
                body,
                debug_capture,
                on_update,
                is_canceled,
                network,
                private_trace,
            )
            .await
        }
    }
}

/// Applies every complete buffered SSE line while the stream remains active.
///
/// Cancellation is authoritative before deadline expiry at each line boundary.
/// The caller-owned deadlines retain their existing absolute and semantic-idle
/// renewal behavior.
#[allow(clippy::too_many_arguments)]
fn process_active_sse_lines(
    pending: &mut SseLineBuffer,
    state: &mut State,
    deadlines: &mut deadlines::StreamDeadlines,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    private_trace: &mut Option<private_trace::AttemptTrace>,
    now: &mut impl FnMut() -> Instant,
) -> Result<SseLineControl, Error> {
    let decode_started = private_trace::started(private_trace);
    let mut callback_elapsed = private_trace.as_ref().map(|_| Duration::ZERO);
    let control = process_complete_sse_lines(pending, |line| {
        if is_canceled() {
            return Err(Error::Canceled);
        }
        if deadlines.expired(now()) {
            return Err(Error::StreamFailure);
        }
        if let Some(data) = line.strip_prefix("data:").map(str::trim_start) {
            if data == "[DONE]" {
                if state.require_response_completed {
                    return Err(Error::UnsupportedOutput);
                }
                state.terminalize(TerminalKind::Completed)?;
                if let Some(trace) = private_trace.as_mut() {
                    trace.terminal();
                }
                return Ok(SseLineControl::Break);
            }
            let qualifying_progress = state.apply_event(data)?;
            if let Some(trace) = private_trace.as_mut() {
                trace.associated_event();
                if qualifying_progress {
                    trace.semantic_qualified();
                }
            }
            let callback_started = private_trace::started(private_trace);
            on_update(AttemptUpdate::Progress(state.progress_view()));
            if let (Some(elapsed), Some(started)) = (callback_elapsed.as_mut(), callback_started) {
                *elapsed = elapsed.saturating_add(started.elapsed());
            }
            if qualifying_progress {
                deadlines.renew_for_qualifying_progress(now());
            }
            if state.terminal.is_some() {
                if let Some(trace) = private_trace.as_mut() {
                    trace.terminal();
                }
                return Ok(SseLineControl::Break);
            }
        }
        Ok(SseLineControl::Continue)
    });
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), decode_started) {
        trace.decoded_excluding(started, callback_elapsed.unwrap_or_default(), false);
    }
    control
}

#[allow(clippy::too_many_arguments)]
async fn stream_sse(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    body: &AttemptRequest<'_>,
    debug_capture: DebugCapture,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    private_trace: &mut Option<private_trace::AttemptTrace>,
) -> Result<State, (Error, AttemptProgress)> {
    let url = format!("{}/responses", config.base_url.trim_end_matches('/'));
    let client =
        if matches!(body, AttemptRequest::Prepared(request) if request.without_transport_retries) {
            network.client_for_without_retries(&url)
        } else {
            network.client_for(&url)
        }
        .map_err(|error| (Error::Outbound(error), State::default().progress()))?;
    let serialization_started = private_trace::started(private_trace);
    let serialized =
        serde_json::to_string(body).map_err(|_| (Error::Json, State::default().progress()))?;
    let request_bytes = serialized.len();
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), serialization_started) {
        trace.serialization_finished(started, serialized.len());
    }
    let mut request = client
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(serialized);
    if !config.api_key.trim().is_empty() {
        request = request.bearer_auth(&config.api_key);
    }
    if is_canceled() {
        return Err((Error::Canceled, State::default().progress()));
    }
    let capture_started = private_trace::started(private_trace);
    debug_capture.submit_request(prompt, config, model, body);
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), capture_started) {
        trace.capture_finished(started);
    }
    if is_canceled() {
        return Err((Error::Canceled, State::default().progress()));
    }
    let header_deadline = Instant::now() + deadlines::REQUEST_CONNECT_HEADER_TIMEOUT;
    let mut send = Box::pin(request.send());
    if let Some(trace) = private_trace.as_mut() {
        trace.record_dispatch();
    }
    on_update(AttemptUpdate::Dispatched(Instant::now()));
    if let Some(cache) = &debug_capture.cache {
        let (input_items, reasoning_selector) = body.diagnostic_fields();
        cache.dispatch(
            prompt,
            config,
            model,
            input_items,
            reasoning_selector,
            request_bytes,
        );
    }
    let response = loop {
        tokio::select! {
            response = &mut send => break response.map_err(|error| {
                (Error::Outbound(network.reqwest_error(
                    &url, tau_provider::OutboundPhase::Request, &error,
                )), State::default().progress())
            })?,
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(header_deadline)) => {
                return Err((Error::StreamFailure, State::default().progress()));
            }
            () = tokio::time::sleep(CANCELLATION_POLL_INTERVAL) => {
                if is_canceled() {
                    return Err((Error::Canceled, State::default().progress()));
                }
                if header_deadline <= Instant::now() {
                    return Err((Error::StreamFailure, State::default().progress()));
                }
            }
        }
    };
    if header_deadline <= Instant::now() {
        return Err((Error::StreamFailure, State::default().progress()));
    }
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let retry_after = response_retry_after(&response);
        if let Some(error) = network.proxy_response_error(&url, status) {
            return Err((Error::Outbound(error), State::default().progress()));
        }
        let body = read_capped_error_body(
            response,
            is_canceled,
            deadlines::StreamDeadlines::new(Instant::now()),
        )
        .await
        .map_err(|error| (error, State::default().progress()))?;
        return Err((
            Error::Http {
                status,
                body,
                retry_after,
            },
            State::default().progress(),
        ));
    }
    let mut response = response;
    let mut state = State {
        require_response_completed: match body {
            AttemptRequest::Standard(_) => false,
            AttemptRequest::Prepared(request) => request.require_response_completed,
        },
        non_retryable_incomplete_reasons: match body {
            AttemptRequest::Standard(_) => &[],
            AttemptRequest::Prepared(request) => request.non_retryable_incomplete_reasons,
        },
        debug_capture,
        ..Default::default()
    };
    let mut pending = SseLineBuffer::default();
    let mut deadlines = deadlines::StreamDeadlines::new(Instant::now());
    loop {
        if is_canceled() {
            return Err((Error::Canceled, state.progress()));
        }
        let mut next_chunk = Box::pin(response.chunk());
        let chunk = loop {
            tokio::select! {
                chunk = &mut next_chunk => break chunk.map_err(|error| {
                    (Error::Outbound(network.reqwest_error(
                        &url, tau_provider::OutboundPhase::Body, &error,
                    )), state.progress())
                })?,
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadlines.next_deadline())) => {
                    return Err((Error::StreamFailure, state.progress()));
                }
                () = tokio::time::sleep(CANCELLATION_POLL_INTERVAL) => {
                    if is_canceled() {
                        return Err((Error::Canceled, state.progress()));
                    }
                    if deadlines.expired(Instant::now()) {
                        return Err((Error::StreamFailure, state.progress()));
                    }
                }
            }
        };
        let Some(chunk) = chunk else {
            return Ok(state);
        };
        if let Some(trace) = private_trace.as_mut() {
            trace.first_input(chunk.len());
        }
        if deadlines.expired(Instant::now()) {
            return Err((Error::StreamFailure, state.progress()));
        }
        state.bytes = state.bytes.saturating_add(chunk.len() as u64);
        if MAX_RESPONSE_BYTES < state.bytes {
            return Err((Error::StreamFailure, state.progress()));
        }
        pending.append(&chunk);
        let control = process_active_sse_lines(
            &mut pending,
            &mut state,
            &mut deadlines,
            on_update,
            is_canceled,
            private_trace,
            &mut Instant::now,
        );
        let control = control.map_err(|error| (error, state.progress()))?;
        if control == SseLineControl::Break {
            return Ok(state);
        }
    }
}

async fn read_capped_error_body(
    mut response: reqwest::Response,
    is_canceled: &mut impl FnMut() -> bool,
    deadlines: deadlines::StreamDeadlines,
) -> Result<String, Error> {
    let mut body = Vec::new();
    while body.len() < MAX_HTTP_ERROR_BODY_BYTES as usize {
        let mut next_chunk = Box::pin(response.chunk());
        let chunk = loop {
            tokio::select! {
                chunk = &mut next_chunk => break chunk,
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadlines.next_deadline())) => {
                    return Err(Error::StreamFailure);
                }
                () = tokio::time::sleep(CANCELLATION_POLL_INTERVAL) => {
                    if is_canceled() {
                        return Err(Error::Canceled);
                    }
                    if deadlines.expired(Instant::now()) {
                        return Err(Error::StreamFailure);
                    }
                }
            }
        };
        if is_canceled() {
            return Err(Error::Canceled);
        }
        if deadlines.expired(Instant::now()) {
            return Err(Error::StreamFailure);
        }
        let chunk = match chunk {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            // Keep the status and Retry-After, but never classify a partial
            // body.
            Err(_) => return Ok(String::new()),
        };
        let remaining = (MAX_HTTP_ERROR_BODY_BYTES as usize).saturating_sub(body.len());
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn output_index(event: &Value) -> Result<u32, Error> {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
        .filter(|index| *index < MAX_OUTPUT_ITEMS)
        .ok_or(Error::UnsupportedOutput)
}

fn reasoning_item_id(item: &Value) -> Result<Option<ReasoningItemId>, Error> {
    item.get("id")
        .map(|id| {
            id.as_str()
                .map(|id| ReasoningItemId(id.to_owned()))
                .ok_or(Error::UnsupportedOutput)
        })
        .transpose()
}

fn reasoning_content_index(event: &Value) -> Result<ReasoningContentIndex, Error> {
    event
        .get("content_index")
        .and_then(Value::as_u64)
        .and_then(|index| u32::try_from(index).ok())
        .map(ReasoningContentIndex)
        .ok_or(Error::UnsupportedOutput)
}

fn reasoning_slots_agree(streamed: &Slot, terminal: &Slot) -> bool {
    if terminal.state != SlotState::ReasoningCompleted {
        return false;
    }
    if streamed.reasoning_item_id.is_some()
        && streamed.reasoning_item_id != terminal.reasoning_item_id
    {
        return false;
    }
    if streamed.reasoning_text.is_some() && streamed.reasoning_text != terminal.reasoning_text {
        return false;
    }
    streamed.state != SlotState::ReasoningCompleted || streamed.item == terminal.item
}

fn validated_reasoning(item: &Value, phase: OutputItemPhase) -> Result<PlainReasoning, Error> {
    if item.get("status").is_some_and(|status| !status.is_string()) {
        return Err(Error::UnsupportedOutput);
    }
    if item
        .get("encrypted_content")
        .is_some_and(|encrypted| !encrypted.is_string())
    {
        return Err(Error::UnsupportedOutput);
    }
    if let Some(summary) = item.get("summary") {
        let parts = summary.as_array().ok_or(Error::UnsupportedOutput)?;
        for part in parts {
            if part["type"].as_str() == Some("summary_text") && !part["text"].is_string() {
                return Err(Error::UnsupportedOutput);
            }
        }
    }
    let Some(content) = item.get("content") else {
        if !matches!(phase, OutputItemPhase::Added)
            && item.get("summary").is_none()
            && item.get("encrypted_content").is_none()
        {
            return Err(Error::UnsupportedOutput);
        }
        return Ok(PlainReasoning {
            parts: BTreeMap::new(),
            display: None,
        });
    };
    let parts = content.as_array().ok_or(Error::UnsupportedOutput)?;
    if !matches!(phase, OutputItemPhase::Added)
        && parts.is_empty()
        && item.get("summary").is_none()
        && item.get("encrypted_content").is_none()
    {
        return Err(Error::UnsupportedOutput);
    }
    let mut reasoning_parts = BTreeMap::new();
    for (index, part) in parts.iter().enumerate() {
        if part["type"].as_str() != Some("reasoning_text") {
            continue;
        }
        reasoning_parts.insert(
            ReasoningContentIndex(u32::try_from(index).map_err(|_| Error::UnsupportedOutput)?),
            part["text"]
                .as_str()
                .ok_or(Error::UnsupportedOutput)?
                .to_owned(),
        );
    }
    let text = reasoning_parts.values().cloned().collect::<String>();
    Ok(PlainReasoning {
        parts: reasoning_parts,
        display: (!text.is_empty()).then_some(ReasoningTextItem {
            kind: ReasoningTextKind::Full,
            text,
        }),
    })
}

fn tool_call_extra_fields(item: &Value) -> Option<tau_proto::CborValue> {
    let object = item.as_object()?;
    let extras = object
        .iter()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "type" | "id" | "status" | "call_id" | "name" | "arguments" | "input"
            )
        })
        .map(|(key, value)| {
            (
                tau_proto::CborValue::Text(key.clone()),
                tau_proto::json_to_cbor(value),
            )
        })
        .collect::<Vec<_>>();
    (!extras.is_empty()).then_some(tau_proto::CborValue::Map(extras))
}

fn message_item(text: &str) -> ContextItem {
    ContextItem::Message(MessageItem {
        provider_content: Vec::new(),
        role: ContextRole::Assistant,
        content: vec![ContentPart::Text {
            text: text.to_owned(),
        }],
        phase: None,
        responses_raw_json: None,
    })
}

fn append_text(message: &mut MessageItem, text: &str) {
    match message.content.last_mut() {
        Some(ContentPart::Text { text: existing })
        | Some(ContentPart::HarnessInternalText { text: existing, .. }) => existing.push_str(text),
        Some(ContentPart::SyntheticCompactionSummary { .. }) => {
            message.content.push(ContentPart::Text {
                text: text.to_owned(),
            });
        }
        Some(ContentPart::UrlCitation { .. }) | Some(ContentPart::CitationMetadataInvalid) => {
            message.content.push(ContentPart::Text {
                text: text.to_owned(),
            })
        }
        None => message.content.push(ContentPart::Text {
            text: text.to_owned(),
        }),
    }
}

fn parse_usage(value: Option<&Value>) -> Option<ProviderTokenUsage> {
    let value = value?;
    let input = value["input_tokens"].as_u64()?;
    let reads = value
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64);
    let writes = value
        .pointer("/input_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .or_else(|| value["cache_write_tokens"].as_u64());
    let cache = (reads.is_some() || writes.is_some()).then(|| {
        Box::new(
            tau_proto::ProviderCacheUsage {
                read_tokens: reads,
                write_tokens: writes,
                miss_tokens: None,
                cacheable_prefix_tokens: None,
                refresh_reason: Some(tau_proto::ProviderCacheRefreshReason::OrdinaryRequest),
                expiry_confidence: Some(tau_proto::ProviderCacheExpiryConfidence::Unknown),
                avoided_prefill_tokens: reads,
                storage_token_micros: None,
            }
            .normalized(input),
        )
    });
    Some(ProviderTokenUsage {
        model: None,
        prompt_sent_tokens: input,
        prompt_cached_tokens: cache
            .as_deref()
            .and_then(|cache| cache.read_tokens)
            .unwrap_or(0),
        prompt_cache_read_ceiling_tokens: None,
        cache,
        response_received_tokens: value["output_tokens"].as_u64()?,
    })
}

/// Request source selected before the shared finite attempt starts.
#[derive(Serialize)]
#[serde(untagged)]
enum AttemptRequest<'a> {
    /// Unchanged generic lowering for SSE and WebSocket.
    Standard(RequestBody),
    /// Provider-owned exact JSON, restricted to the SSE transport.
    Prepared(&'a PreparedSseRequest),
}

impl AttemptRequest<'_> {
    /// Read actual wire scalars without exposing arbitrary request content.
    fn diagnostic_fields(&self) -> (usize, Option<&'static str>) {
        match self {
            Self::Standard(body) => (body.input.len(), body.reasoning.effort),
            Self::Prepared(body) => (body.input_items, body.reasoning_selector),
        }
    }
}

/// Preserve ordinary lowering, or admit one matching pre-lowered SSE envelope.
fn select_request<'a>(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    request: Option<&'a PreparedSseRequest>,
) -> Result<AttemptRequest<'a>, Error> {
    match request {
        Some(request)
            if config.transport == Transport::Sse && request.model == model.id.as_str() =>
        {
            Ok(AttemptRequest::Prepared(request))
        }
        Some(_) => Err(Error::InvalidRequest),
        None => build_request(prompt, config, model).map(AttemptRequest::Standard),
    }
}

/// Serializable public Responses request with raw replay-capable input items.
#[derive(Serialize)]
struct RequestBody {
    /// Upstream model identifier.
    model: String,
    /// Complete typed transcript for stateless replay.
    input: Vec<ResponsesInputItem>,
    /// Public Responses attempts always request SSE output.
    stream: bool,
    /// Harness-selected reasoning effort lowered to the public Responses shape.
    reasoning: Reasoning,
    /// Optional provider instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    /// Stable agent-derived cache key for a cache-capable public route.
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    /// OpenAI cache mode and lifetime for a cache-capable public route.
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_options: Option<PromptCacheOptions>,
    /// Optional output-token limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    /// Function tool definitions.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    /// Optional closed tool selection.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
}

/// One borrowed item in the provider-visible context timeline.
#[derive(Clone, Copy)]
enum BorrowedContextItem<'a> {
    /// An item stored directly in a user-input or assistant-response block.
    Context(&'a ContextItem),
    /// A tool result stored without its enclosing `ContextItem` discriminant.
    ToolResult(&'a tau_proto::ToolResultItem),
}

/// Iterator over one borrowed semantic context block.
enum BorrowedBlockItems<'a> {
    /// Direct context items.
    Context(std::slice::Iter<'a, ContextItem>),
    /// Tool-result block items.
    ToolResults(std::slice::Iter<'a, tau_proto::ToolResultItem>),
}

impl<'a> Iterator for BorrowedBlockItems<'a> {
    type Item = BorrowedContextItem<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Context(items) => items.next().map(BorrowedContextItem::Context),
            Self::ToolResults(items) => items.next().map(BorrowedContextItem::ToolResult),
        }
    }
}

/// Iterates over a prompt context without cloning its complete item payloads.
fn borrowed_context_items(
    context: &tau_proto::PromptContext,
) -> impl Iterator<Item = BorrowedContextItem<'_>> {
    context.blocks.iter().flat_map(|block| match block {
        tau_proto::ContextBlock::UserInput(block) => {
            BorrowedBlockItems::Context(block.items.iter())
        }
        tau_proto::ContextBlock::AssistantResponse(block) => {
            BorrowedBlockItems::Context(block.output_items.iter())
        }
        tau_proto::ContextBlock::ToolResults(block) => {
            BorrowedBlockItems::ToolResults(block.items.iter())
        }
    })
}

/// Public Responses reasoning options for one request.
#[derive(Serialize)]
struct Reasoning {
    /// Upstream spelling for the harness-effective reasoning effort.
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResponsesInputItem {
    /// Exact provider JSON retained for cache-stable replay.
    Raw(Box<RawValue>),
    /// Semantically constructed input item.
    Json(Value),
    /// Tau-constructed non-assistant message eligible for a cache breakpoint.
    TauInputMessage(Value),
    /// Tau-constructed standalone output with cache-eligible input text.
    TauStandaloneOutput(Value),
}

/// Exact cache policy accepted by the public Responses wire API.
#[derive(Serialize)]
struct PromptCacheOptions {
    /// Explicit or implicit cache breakpoint selection.
    mode: &'static str,
    /// OpenAI's currently supported cache lifetime.
    ttl: &'static str,
}

fn build_request(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
) -> Result<RequestBody, Error> {
    let mut input = borrowed_context_items(&prompt.context)
        .map(|item| lower_borrowed_item(item, config.standalone_tool_outputs))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let tail = if let Some((prefix, tail)) = config.developer_prompt_parts(model, prompt) {
        input.insert(
            0,
            ResponsesInputItem::TauInputMessage(serde_json::json!({
                "role": "developer",
                "content": [{"type": "input_text", "text": prefix}],
            })),
        );
        tail
    } else {
        &prompt.system_prompt
    };
    let tools = prompt
        .tools
        .iter()
        .map(lower_tool)
        .collect::<Result<Vec<_>, _>>()?;
    let tool_choice = match (prompt.tool_choice, prompt.tools.is_empty()) {
        (ToolChoice::None, _) => Some("none".to_owned()),
        (ToolChoice::Auto, false) => Some("auto".to_owned()),
        _ => None,
    };
    let explicit_cache = config
        .prompt_cache
        .is_some_and(|cache| cache.mode == PromptCacheMode::Explicit);
    if explicit_cache && !mark_first_input_text(&mut input) {
        return Err(Error::InvalidRequest);
    }
    Ok(RequestBody {
        model: model.id.as_str().to_owned(),
        input,
        stream: true,
        reasoning: Reasoning {
            effort: prompt
                .model_params
                .effort
                .effective
                .selector()
                .map(effort_wire),
        },
        instructions: (!tail.trim().is_empty()).then(|| tail.to_owned()),
        prompt_cache_key: config
            .prompt_cache
            .is_some()
            .then(|| format!("tau:{}", prompt.agent_id)),
        prompt_cache_options: config.prompt_cache.map(|cache| PromptCacheOptions {
            mode: cache.mode.wire(),
            ttl: cache.ttl.wire(),
        }),
        max_output_tokens: (config.max_output_tokens != 0).then_some(config.max_output_tokens),
        tools,
        tool_choice,
    })
}

/// Return the exact serialized public Responses request body after all
/// provider-specific lowering.
pub fn serialized_request_bytes(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
) -> Option<u64> {
    let body = build_request(prompt, config, model).ok()?;
    serde_json::to_vec(&body)
        .ok()
        .and_then(|encoded| u64::try_from(encoded.len()).ok())
}

fn effort_wire(effort: NativeReasoningEffort) -> &'static str {
    match effort {
        NativeReasoningEffort::None => "none",
        NativeReasoningEffort::Minimal => "minimal",
        NativeReasoningEffort::Low => "low",
        NativeReasoningEffort::Medium => "medium",
        NativeReasoningEffort::High => "high",
        NativeReasoningEffort::XHigh => "xhigh",
        NativeReasoningEffort::Max => "max",
    }
}

fn lower_borrowed_item(
    item: BorrowedContextItem<'_>,
    standalone_tool_outputs: bool,
) -> Result<Option<ResponsesInputItem>, Error> {
    let item = match item {
        BorrowedContextItem::Context(item) => item,
        BorrowedContextItem::ToolResult(result) => {
            return lower_tool_result(result);
        }
    };
    match item {
        ContextItem::Message(message)
            if standalone_tool_outputs && message.role == ContextRole::ToolData =>
        {
            let mut output: Vec<_> = message
                .content
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text }
                    | ContentPart::SyntheticCompactionSummary { text }
                    | ContentPart::HarnessInternalText { text, .. } => {
                        Some(serde_json::json!({"type": "input_text", "text": text}))
                    }
                    ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => None,
                })
                .collect();
            if !message.provider_content.is_empty() {
                output.push(serde_json::json!({"type":"input_text","text":"[image omitted: unsupported background tool image]"}));
            }
            Ok((!output.is_empty()).then(|| ResponsesInputItem::TauStandaloneOutput(serde_json::json!({
                "type": "function_call_output", "namespace": "agent", "name": "tool_data", "output": output,
            }))))
        }
        ContextItem::Message(message) => {
            if message.role == ContextRole::Assistant
                && let Some(raw) = &message.responses_raw_json
            {
                let mut value =
                    serde_json::from_str::<Value>(raw).map_err(|_| Error::UnsupportedOutput)?;
                if !is_text_assistant_message(&value) {
                    return Err(Error::UnsupportedOutput);
                }
                let original = value.clone();
                rebase_assistant_message(&mut value, message);
                if value == original {
                    return RawValue::from_string(raw.clone())
                        .map(ResponsesInputItem::Raw)
                        .map(Some)
                        .map_err(|_| Error::UnsupportedOutput);
                }
                return Ok(Some(ResponsesInputItem::Json(value)));
            }
            let role = match message.role {
                ContextRole::System => "system",
                ContextRole::Developer => "developer",
                ContextRole::User | ContextRole::ToolData => "user",
                ContextRole::Assistant => "assistant",
            };
            let mut text = message
                .content
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text }
                    | ContentPart::SyntheticCompactionSummary { text }
                    | ContentPart::HarnessInternalText { text, .. } => text.as_str(),
                    ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => "",
                })
                .collect::<Vec<_>>()
                .join("\n");
            if message.role == ContextRole::ToolData && !message.provider_content.is_empty() {
                text.push_str("\n[image omitted: unsupported background tool image]");
            }
            let part_type = if message.role == ContextRole::Assistant {
                "output_text"
            } else {
                "input_text"
            };
            Ok((!text.is_empty()).then(|| {
                let value = serde_json::json!({
                    "role": role,
                    "content": [{"type": part_type, "text": text}],
                });
                if message.role == ContextRole::Assistant {
                    ResponsesInputItem::Json(value)
                } else {
                    ResponsesInputItem::TauInputMessage(value)
                }
            }))
        }
        ContextItem::ToolCall(call) if call.tool_type == ToolType::Function => {
            Ok(Some(ResponsesInputItem::Json(lower_call(call))))
        }
        ContextItem::ToolResult(result) => lower_tool_result(result),
        ContextItem::ToolCall(_) => Err(Error::UnsupportedTool),
        ContextItem::Reasoning(item) => {
            let value = serde_json::from_str::<Value>(item.raw_json())
                .map_err(|_| Error::UnsupportedOutput)?;
            if value["type"].as_str() != Some("reasoning") {
                return Err(Error::UnsupportedOutput);
            }
            reasoning_item_id(&value)?;
            validated_reasoning(&value, OutputItemPhase::Completed)?;
            RawValue::from_string(item.raw_json().to_owned())
                .map(ResponsesInputItem::Raw)
                .map(Some)
                .map_err(|_| Error::UnsupportedOutput)
        }
        ContextItem::UnknownProviderItem(_) | ContextItem::LocalCompactionNarrative(_) => {
            Err(Error::UnsupportedOutput)
        }
        ContextItem::ReasoningText(_) => Ok(None),
        ContextItem::CompactionTrigger => Err(Error::UnsupportedOutput),
        ContextItem::Compaction(item) => {
            item.validate_kind(tau_proto::OpaqueProviderItemKind::Compaction)
                .map_err(|_| Error::UnsupportedOutput)?;
            RawValue::from_string(item.raw_json().to_owned())
                .map(ResponsesInputItem::Raw)
                .map(Some)
                .map_err(|_| Error::UnsupportedOutput)
        }
    }
}

/// Test-facing direct-item lowering adapter.
#[cfg(test)]
fn lower_item(item: &ContextItem) -> Result<Option<ResponsesInputItem>, Error> {
    lower_borrowed_item(BorrowedContextItem::Context(item), false)
}

/// Lowers one borrowed tool result without constructing a temporary
/// `ContextItem::ToolResult` wrapper.
fn lower_tool_result(
    result: &tau_proto::ToolResultItem,
) -> Result<Option<ResponsesInputItem>, Error> {
    if result.tool_type != ToolType::Function {
        return Err(Error::UnsupportedTool);
    }
    Ok(Some(ResponsesInputItem::Json(serde_json::json!({
        "type": "function_call_output",
        "call_id": result.call_id,
        "output": render_tool_result(result),
    }))))
}

fn mark_first_input_text(input: &mut [ResponsesInputItem]) -> bool {
    for item in input {
        let parts = match item {
            ResponsesInputItem::TauInputMessage(message) => &mut message["content"],
            ResponsesInputItem::TauStandaloneOutput(output) => &mut output["output"],
            ResponsesInputItem::Raw(_) | ResponsesInputItem::Json(_) => continue,
        };
        let Some(content) = parts.as_array_mut() else {
            continue;
        };
        let Some(part) = content.iter_mut().find(|part| {
            part["type"] == "input_text"
                && part["text"].as_str().is_some_and(|text| !text.is_empty())
        }) else {
            continue;
        };
        let Some(object) = part.as_object_mut() else {
            continue;
        };
        object.insert(
            "prompt_cache_breakpoint".to_owned(),
            serde_json::json!({"mode": "explicit"}),
        );
        return true;
    }
    false
}

/// Recognized output families retain their validation, even when unsupported
/// by this adapter; other kinds have no semantic projection.
fn known_output_item(value: &Value) -> bool {
    matches!(
        value["type"].as_str(),
        Some(
            "message"
                | "reasoning"
                | "function_call"
                | "custom_tool_call"
                | "web_search_call"
                | "compaction"
        )
    )
}

fn is_text_assistant_message(value: &Value) -> bool {
    value["type"] == "message"
        && value["role"] == "assistant"
        && value["content"].as_array().is_some_and(|parts| {
            parts.iter().all(|part| match part["type"].as_str() {
                Some("output_text" | "text") => part["text"].is_string(),
                Some("refusal") => false,
                _ => true,
            })
        })
}

fn rebase_assistant_message(value: &mut Value, message: &MessageItem) {
    let text = message
        .content
        .iter()
        .map(|part| match part {
            ContentPart::Text { text }
            | ContentPart::SyntheticCompactionSummary { text }
            | ContentPart::HarnessInternalText { text, .. } => text.as_str(),
            ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => "",
        })
        .collect::<Vec<_>>()
        .join("\n");
    let original_text = value["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| matches!(part["type"].as_str(), Some("output_text" | "text")))
        .filter_map(|part| part["text"].as_str())
        .collect::<String>();
    if original_text == text {
        return;
    }
    value["content"] = Value::Array(vec![
        serde_json::json!({"type": "output_text", "text": text, "annotations": []}),
    ]);
}

fn lower_call(call: &ToolCallItem) -> Value {
    let arguments = call.raw_arguments_json.clone().unwrap_or_else(|| {
        serde_json::to_string(&cbor_to_json(&call.arguments)).unwrap_or_else(|_| "{}".to_owned())
    });
    let mut value = serde_json::json!({
        "type": "function_call",
        "call_id": call.call_id,
        "name": call.name,
        "arguments": arguments,
    });
    if let Some(envelope) = &call.responses_envelope {
        if let Some(id) = &envelope.item_id {
            value["id"] = Value::String(id.clone());
        }
        if let Some(status) = &envelope.status {
            value["status"] = Value::String(status.clone());
        }
        if let Some(tau_proto::CborValue::Map(fields)) = &envelope.extra_fields
            && let Value::Object(object) = &mut value
        {
            for (key, value) in fields {
                if let tau_proto::CborValue::Text(key) = key {
                    object
                        .entry(key.clone())
                        .or_insert_with(|| cbor_to_json(value));
                }
            }
        }
    }
    value
}

fn lower_tool(tool: &ToolDefinition) -> Result<Value, Error> {
    if tool.tool_type != ToolType::Function {
        return Err(Error::UnsupportedTool);
    }
    Ok(serde_json::json!({
        "type": "function",
        "name": tool.model_visible_name.as_ref().unwrap_or(&tool.name),
        "description": tool.description,
        "parameters": tool.parameters,
    }))
}

fn render_tool_result(result: &tau_proto::ToolResultItem) -> String {
    let mut text = result.render_provider_text();
    if !result.provider_content.is_empty() {
        text.push('\n');
        text.push_str(IMAGE_OMISSION_MARKER);
    }
    text
}

fn cbor_to_json(value: &tau_proto::CborValue) -> Value {
    match value {
        tau_proto::CborValue::Null => Value::Null,
        tau_proto::CborValue::Bool(value) => Value::Bool(*value),
        tau_proto::CborValue::Integer(value) => Value::Number(
            serde_json::Number::from_i128((*value).into()).unwrap_or_else(|| 0.into()),
        ),
        tau_proto::CborValue::Float(value) => serde_json::Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        tau_proto::CborValue::Text(value) => Value::String(value.clone()),
        tau_proto::CborValue::Bytes(value) => Value::Array(
            value
                .iter()
                .map(|byte| Value::Number((*byte).into()))
                .collect(),
        ),
        tau_proto::CborValue::Array(items) => {
            Value::Array(items.iter().map(cbor_to_json).collect())
        }
        tau_proto::CborValue::Map(items) => Value::Object(
            items
                .iter()
                .map(|(key, value)| {
                    let key = match key {
                        tau_proto::CborValue::Text(value) => value.clone(),
                        _ => serde_json::to_string(&cbor_to_json(key)).unwrap_or_default(),
                    };
                    (key, cbor_to_json(value))
                })
                .collect(),
        ),
        tau_proto::CborValue::Tag(_, value) => cbor_to_json(value),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod deadlines_tests;
#[cfg(test)]
mod tests;
