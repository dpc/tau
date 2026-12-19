//! OpenAI-compatible Chat Completions backend helpers.
//!
//! Component responsibilities and provider/replay trust boundaries are
//! documented in `ARCH-tau-provider-chat-completions`.

mod cache_diagnostic;
mod canonical_identifier;
mod capture_correlation;
mod compact_stream;
mod response_format;
mod retry_detail;
mod route_images;

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
#[cfg(test)]
use std::io::Read;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use std::{cell as path_std_cell, io as path_std_io};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use canonical_identifier::{CanonicalIdentifierFamily, is_context_window_identifier};
use capture_correlation::CaptureCorrelation;
pub use retry_detail::RetryDetail;
pub use route_images::ImageLimits;
use route_images::RouteImages;
use serde::Serialize;
#[cfg(test)]
use tau_proto::ToolResultStatus;
use tau_proto::{
    ContentPart, ContextItem, ContextRole, ModelName, OpaqueProviderItem, ProviderStopReason,
    ProviderTokenUsage, ReasoningTextItem, ReasoningTextKind, ToolCallItem, ToolChoice,
    ToolDefinition, ToolType,
};
use tau_provider::cache_diagnostic::CacheDiagnostics;
use tau_provider::retry_policy::{
    RetryClass, RetryDecision, classify_error_code, parse_json_reset_hint, parse_retry_after,
};
use tau_provider::{
    StreamRepetitionGuard, StreamRepetitionKey,
    debug_capture_writer as path_tau_provider_debug_capture_writer,
    private_attempt_trace as private_trace, provider_attempt_timing as attempt_timing,
};
use tokio::runtime as path_tokio_runtime;

const LOG_TARGET: &str = "provider-chat-completions";

#[cfg(test)]
thread_local! {
    /// Attempt-path capture sink used only by focused transport tests.
    static TEST_DEBUG_CAPTURES: std::cell::RefCell<Option<Vec<path_tau_provider_debug_capture_writer::ProviderDebugCapture>>> =
        const { std::cell::RefCell::new(None) };
    /// Attempt-local deadline limits used by focused production-path tests.
    static TEST_REQUEST_DEADLINE_LIMITS: Cell<Option<(Duration, Duration)>> =
        const { Cell::new(None) };
    /// Deterministic request clock used by focused production-path tests.
    static TEST_REQUEST_NOW: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Submit one private capture through production transport or the focused test
/// sink.
fn submit_provider_capture(capture: path_tau_provider_debug_capture_writer::ProviderDebugCapture) {
    #[cfg(test)]
    let mut capture = Some(capture);
    #[cfg(test)]
    if TEST_DEBUG_CAPTURES.with(|captures| {
        let mut captures = captures.borrow_mut();
        captures.as_mut().is_some_and(|sink| {
            sink.push(capture.take().expect("capture is submitted once"));
            true
        })
    }) {
        return;
    }
    #[cfg(test)]
    let capture = capture.expect("test sink did not consume capture");
    tau_provider::debug_capture_writer::submit_provider_debug_capture(capture);
}
/// Default Chat Completions output-token cap Tau sends when no
/// provider-specific override is set.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 8192;
const STREAM_READ_POLL_TIMEOUT: Duration = Duration::from_secs(1);
/// Default semantic-output idle limit in positive seconds.
pub const DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS: NonZeroU32 =
    NonZeroU32::new(300).expect("positive default timeout");
#[cfg(test)]
const STREAM_IDLE_TIMEOUT: Duration =
    Duration::from_secs(DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS.get() as u64);
const STREAM_ABSOLUTE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;
const MAX_DEBUG_EVENTS: usize = 4096;
const MAX_DEBUG_RAW_EVENT_ARRAY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_HTTP_ERROR_BODY_BYTES: u64 = 64 * 1024;
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_REQUEST_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const MAX_REQUEST_IMAGE_DATA_URL_BYTES: usize = 32 * 1024 * 1024;

/// Read the monotonic clock used only for request lifetime enforcement.
fn request_now() -> Instant {
    #[cfg(test)]
    if let Some(now) = TEST_REQUEST_NOW.with(Cell::get) {
        return now;
    }
    Instant::now()
}

/// Semantic-idle and absolute deadlines for one dispatched backend request.
struct RequestDeadlines {
    /// Non-renewable request dispatch time.
    dispatched_at: Instant,
    /// Last accepted semantic assistant output, initially request dispatch.
    semantic_progress_at: Instant,
    /// Last observed parser generation for accepted semantic assistant output.
    semantic_progress_generation: u64,
    /// Idle duration selected when the request was dispatched.
    idle_timeout: Duration,
    /// Absolute duration selected when the request was dispatched.
    absolute_timeout: Duration,
}

impl RequestDeadlines {
    /// Start both request clocks at backend dispatch.
    fn new(dispatched_at: Instant, idle_timeout_secs: NonZeroU32) -> Self {
        let idle_timeout = Duration::from_secs(u64::from(idle_timeout_secs.get()));
        #[cfg(test)]
        let (idle_timeout, absolute_timeout) = TEST_REQUEST_DEADLINE_LIMITS
            .with(Cell::get)
            .unwrap_or((idle_timeout, STREAM_ABSOLUTE_TIMEOUT));
        #[cfg(not(test))]
        let absolute_timeout = STREAM_ABSOLUTE_TIMEOUT;
        Self {
            dispatched_at,
            semantic_progress_at: dispatched_at,
            semantic_progress_generation: 0,
            idle_timeout,
            absolute_timeout,
        }
    }

    /// Renew the idle clock only after the parser accepts new semantic output.
    fn observe(&mut self, state: &StreamState) {
        if self.semantic_progress_generation != state.semantic_progress_generation {
            self.semantic_progress_generation = state.semantic_progress_generation;
            self.semantic_progress_at = state
                .semantic_progress_at
                .expect("a semantic generation always records its acceptance time");
        }
    }

    /// Return whether either request lifetime bound has expired.
    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.semantic_progress_at) >= self.idle_timeout
            || now.duration_since(self.dispatched_at) >= self.absolute_timeout
    }

    /// Bound one cancellation poll by the nearest request deadline.
    fn poll_timeout(&self, now: Instant) -> Duration {
        let idle_remaining = self
            .idle_timeout
            .saturating_sub(now.duration_since(self.semantic_progress_at));
        let absolute_remaining = self
            .absolute_timeout
            .saturating_sub(now.duration_since(self.dispatched_at));
        STREAM_READ_POLL_TIMEOUT
            .min(idle_remaining)
            .min(absolute_remaining)
    }
}

/// Install short request deadlines around one focused production-path test.
#[cfg(test)]
fn with_test_request_deadline_limits<R>(
    idle_timeout: Duration,
    absolute_timeout: Duration,
    now: Instant,
    run: impl FnOnce() -> R,
) -> R {
    TEST_REQUEST_DEADLINE_LIMITS.with(|limits| {
        assert!(
            limits
                .replace(Some((idle_timeout, absolute_timeout)))
                .is_none(),
            "test request deadline override must not nest"
        );
        TEST_REQUEST_NOW.with(|clock| {
            assert!(
                clock.replace(Some(now)).is_none(),
                "test request clock override must not nest"
            );
        });
        let result = run();
        TEST_REQUEST_NOW.with(|clock| clock.set(None));
        limits.set(None);
        result
    })
}

/// Advance the deterministic request clock inside one focused test callback.
#[cfg(test)]
fn set_test_request_now(now: Instant) {
    TEST_REQUEST_NOW.with(|clock| {
        assert!(clock.get().is_some(), "test request clock is not installed");
        clock.set(Some(now));
    });
}

/// Raw provider-event retention for one optional debug response capture.
enum DebugEventCapture {
    /// Debug capture is disabled, so provider events are never cloned or
    /// retained.
    Disabled,
    /// Debug capture is eligible and retains events within the established
    /// event-count and shared raw-message bounds.
    Eligible {
        /// Parsed provider events retained for terminal response capture.
        events: Vec<serde_json::Value>,
        /// Exact compact JSON bytes for the retained event array.
        compact_array_bytes: u64,
    },
    /// The compact raw-event array alone proved that the complete response
    /// capture cannot pass the shared raw-message bound.
    IneligibleOverRawBound,
}

/// Allocation-free byte counter for compact serialization of one borrowed JSON
/// value.
struct CompactJsonByteCounter {
    /// Bytes accepted without exceeding the shared raw-message bound.
    bytes: u64,
    /// Whether serialization proved at least one byte beyond the bound.
    exceeded: bool,
}

impl path_std_io::Write for CompactJsonByteCounter {
    /// Count serialized bytes and abort at the first write that proves the
    /// shared raw-message bound is exceeded.
    fn write(&mut self, buffer: &[u8]) -> path_std_io::Result<usize> {
        let buffer_bytes = u64::try_from(buffer.len()).map_err(|_| {
            self.bytes = MAX_DEBUG_RAW_EVENT_ARRAY_BYTES
                .checked_add(1)
                .expect("protocol bound leaves room for a lower-bound sentinel");
            self.exceeded = true;
            path_std_io::Error::from(path_std_io::ErrorKind::Other)
        })?;
        let Some(next_bytes) = self.bytes.checked_add(buffer_bytes) else {
            self.bytes = MAX_DEBUG_RAW_EVENT_ARRAY_BYTES
                .checked_add(1)
                .expect("protocol bound leaves room for a lower-bound sentinel");
            self.exceeded = true;
            return Err(path_std_io::Error::from(path_std_io::ErrorKind::Other));
        };
        if MAX_DEBUG_RAW_EVENT_ARRAY_BYTES < next_bytes {
            self.bytes = MAX_DEBUG_RAW_EVENT_ARRAY_BYTES
                .checked_add(1)
                .expect("protocol bound leaves room for a lower-bound sentinel");
            self.exceeded = true;
            return Err(path_std_io::Error::from(path_std_io::ErrorKind::Other));
        }
        self.bytes = next_bytes;
        Ok(buffer.len())
    }

    /// The counter has no buffered output.
    fn flush(&mut self) -> path_std_io::Result<()> {
        Ok(())
    }
}

/// Warn once when one attempt first proves its compact raw-event array alone
/// exceeds the shared raw-message bound.
fn warn_debug_raw_event_array_over_bound(
    agent_prompt_id: &tau_proto::AgentPromptId,
    lower_bound: u64,
) {
    tracing::warn!(
        target: LOG_TARGET,
        agent_prompt_id = %agent_prompt_id,
        raw_events_compact_json_bytes_lower_bound = lower_bound,
        "chat completions response debug capture is ineligible: compact raw-event JSON alone exceeds the protocol bound; skipping capture",
    );
}

impl DebugEventCapture {
    /// Start raw-event retention only when debug capture is enabled.
    fn new(enabled: bool) -> Self {
        if enabled {
            Self::Eligible {
                events: Vec::new(),
                compact_array_bytes: 2,
            }
        } else {
            Self::Disabled
        }
    }

    /// Retain one parsed event when capture is enabled and below its event
    /// limit.
    fn record(&mut self, event: &serde_json::Value, agent_prompt_id: &tau_proto::AgentPromptId) {
        let Self::Eligible {
            events,
            compact_array_bytes,
        } = self
        else {
            return;
        };
        if MAX_DEBUG_EVENTS <= events.len() {
            return;
        }
        let initial_bytes = compact_array_bytes
            .checked_add(u64::from(!events.is_empty()))
            .unwrap_or(u64::MAX);
        if MAX_DEBUG_RAW_EVENT_ARRAY_BYTES < initial_bytes {
            *self = Self::IneligibleOverRawBound;
            warn_debug_raw_event_array_over_bound(
                agent_prompt_id,
                MAX_DEBUG_RAW_EVENT_ARRAY_BYTES
                    .checked_add(1)
                    .expect("protocol bound leaves room for a lower-bound sentinel"),
            );
            return;
        }
        let mut counter = CompactJsonByteCounter {
            bytes: initial_bytes,
            exceeded: false,
        };
        let serialized = serde_json::to_writer(&mut counter, event);
        if serialized.is_err() {
            let exceeded = counter.exceeded;
            let lower_bound = counter.bytes;
            *self = Self::IneligibleOverRawBound;
            if exceeded {
                warn_debug_raw_event_array_over_bound(agent_prompt_id, lower_bound);
            }
            return;
        }
        *compact_array_bytes = counter.bytes;
        events.push(event.clone());
    }

    /// Borrow raw events for terminal response capture, or decline the entire
    /// capture after raw-bound ineligibility.
    fn eligible_events(&self) -> Option<&[serde_json::Value]> {
        match self {
            Self::Disabled => Some(&[]),
            Self::Eligible { events, .. } => Some(events),
            Self::IneligibleOverRawBound => None,
        }
    }

    /// Borrow retained events for focused state assertions.
    #[cfg(test)]
    fn events(&self) -> &[serde_json::Value] {
        self.eligible_events().unwrap_or(&[])
    }
}

#[cfg(test)]
std::thread_local! {
    static OUTPUT_MATERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Resolved wire configuration for one finite Chat Completions attempt.
#[derive(Clone)]
pub struct AttemptConfig {
    /// Semantic-output idle limit from dispatch, including response headers.
    /// Accepted assistant output renews it; the absolute limit stays unchanged.
    pub application_idle_timeout_secs: NonZeroU32,
    /// Base URL without `/chat/completions`.
    pub base_url: String,
    /// Optional filesystem Unix socket in place of the TCP/proxy route.
    pub unix_socket: Option<std::path::PathBuf>,
    /// Optional bearer token.
    pub api_key: String,
    /// Maximum requested output tokens, or zero to omit the cap.
    pub max_output_tokens: u32,
    /// Explicit Tau summary compactor limits, or `None` when unsupported.
    pub local_summary_compaction: Option<LocalSummaryCompactionConfig>,
    /// Ordinary wire fields needed only for cache-aligned summary image sizing.
    pub ordinary_image_policy: Option<OrdinaryImagePolicy>,
    /// Non-standard, non-conflicting request members.
    pub extra_body: BTreeMap<String, serde_json::Value>,
    /// Optional OpenAI-compatible request fields supported by this route.
    pub compat: AttemptCompat,
}

/// Ordinary inference overrides used to size the prefix of a local summary.
#[derive(Clone)]
pub struct OrdinaryImagePolicy {
    /// Model- and effort-specific output policy, or zero to omit.
    pub max_output_tokens: u32,
    /// Merged inference fields before summary-specific overrides.
    pub extra_body: BTreeMap<String, serde_json::Value>,
}

/// Validated limits for Tau-owned summary compaction.
pub use tau_provider::local_summary_compaction::Config as LocalSummaryCompactionConfig;

/// Wire capabilities selected by the extension for one attempt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AttemptCompat {
    /// Send supported JSON Schema hints for ordinary tool-free answers.
    pub json_schema: bool,
    /// Send a Lark constraint for marked Scheme exec.code on ordinary
    /// inference.
    pub scheme_exec_grammar: bool,
    /// Send `stream_options.include_usage`.
    pub stream_options: bool,
    /// Send `parallel_tool_calls` when tools are present.
    pub parallel_tool_calls: bool,
    /// Send `tool_choice` when Tau requests automatic or disabled tool use.
    pub tool_choice: bool,
    /// Typed OpenAI prompt-cache controls explicitly selected for this route.
    pub prompt_cache: Option<PromptCache>,
    /// Send the selected reasoning effort with this route's spelling policy.
    pub reasoning_effort: Option<ReasoningEffortWire>,
    /// Assistant reasoning fields emitted during transcript replay.
    pub reasoning_replay: ReasoningReplay,
    /// Reject transcript roles that would create a second system message.
    pub single_initial_system_message: bool,
    /// Use `max_completion_tokens` rather than `max_tokens`.
    pub max_completion_tokens: bool,
    /// Explicit provider usage schema accepted from this route.
    pub cache_usage: CacheUsageCompat,
}

/// Provider-specific spelling for Tau's extended reasoning effort levels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningEffortWire {
    /// Collapse efforts above `high` to the OpenAI-compatible `high` spelling.
    OpenAi,
    /// Preserve extended Tau effort spellings, including literal `xhigh`.
    Literal,
}

/// Assistant reasoning fields emitted during semantic transcript replay.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReasoningReplay {
    /// Emit only `reasoning_content`.
    #[default]
    ReasoningContent,
    /// Emit only `reasoning`.
    Reasoning,
    /// Emit both aliases with identical text.
    Both,
}

/// Exact OpenAI prompt-cache controls selected for one Chat Completions route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PromptCache {
    /// Select whether OpenAI or Tau chooses the cache breakpoint.
    pub mode: PromptCacheMode,
    /// Select the cache lifetime independently from the breakpoint mode.
    pub ttl: PromptCacheTtl,
}

/// Public Chat Completions cache breakpoint selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptCacheMode {
    /// Let OpenAI select an automatic breakpoint without a Tau content marker.
    Implicit,
    /// Mark Tau's stable system-prompt boundary.
    Explicit,
}

/// Public Chat Completions cache lifetime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptCacheTtl {
    /// Request OpenAI's 30-minute cache lifetime.
    Minutes30,
}

impl PromptCacheMode {
    /// Return the exact Chat Completions wire spelling.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Implicit => "implicit",
            Self::Explicit => "explicit",
        }
    }
}

impl PromptCacheTtl {
    /// Return the exact Chat Completions wire spelling.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Minutes30 => "30m",
        }
    }
}

/// Provider-specific cache usage wire schema selected by configuration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CacheUsageCompat {
    /// Ignore cache-specific usage fields.
    #[default]
    None,
    /// Parse OpenAI-compatible cached-read and cache-write counters.
    OpenAi,
    /// Parse DeepSeek-compatible cache hit and miss counters.
    DeepSeek,
}

/// Model wire identity for one attempt.
#[derive(Clone, Debug)]
pub struct AttemptModel {
    /// Upstream model id sent in the request.
    pub id: ModelName,
    /// Whether this exact route accepts native images in Function tool results.
    pub supports_image_tool_results: bool,
    /// Optional request caps, independent of image disclosure authority.
    pub image_limits: Option<ImageLimits>,
}

/// Capability and aggregate image limits for one complete provider request.
///
/// One value travels through every transcript block so capability authority and
/// both byte counters cannot diverge or reset at block boundaries.
struct ImageRequestBudget {
    /// Whether the exact resolved provider/model route accepts image tool
    /// results.
    supports_image_tool_results: bool,
    /// Aggregate canonical encoded image bytes admitted to this request.
    image_bytes: usize,
    /// Deferred selection only on routes with additional request limits.
    route: Option<RouteImages>,
    /// Aggregate base64 data-URL bytes admitted to this request.
    data_url_bytes: usize,
}

impl ImageRequestBudget {
    /// Start one request budget with the exact resolved route capability.
    fn new(supports_image_tool_results: bool, limits: Option<ImageLimits>) -> Self {
        Self {
            supports_image_tool_results,
            image_bytes: 0,
            route: limits.map(RouteImages::new),
            data_url_bytes: 0,
        }
    }

    /// Reserve raw and expanded capacity for one image without partial updates.
    fn reserve(&mut self, image: &tau_proto::ImageContent) -> bool {
        let data_url_len = data_url_len(image);
        let next_image_bytes = self.image_bytes.saturating_add(image.data.len());
        let next_data_url_bytes = self.data_url_bytes.saturating_add(data_url_len);
        if MAX_REQUEST_IMAGE_BYTES < next_image_bytes
            || MAX_REQUEST_IMAGE_DATA_URL_BYTES < next_data_url_bytes
        {
            return false;
        }
        self.image_bytes = next_image_bytes;
        self.data_url_bytes = next_data_url_bytes;
        true
    }
}

#[derive(Debug)]
enum LlmError {
    EmptyResponse,
    /// Redacted route- and phase-scoped shared network failure.
    Outbound(tau_provider::OutboundError),
    HttpStatus(u16, String),
    HttpStatusHinted(u16, String, Duration),
    Io(std::io::Error),
    Json(serde_json::Error),
    RepetitionDetected(tau_provider::StreamRepetition),
    Canceled,
    UnsupportedToolType(ToolType),
    UnknownFinishReason,
    InvalidStream(&'static str),
    ExtraBodyCollision(String),
    InvalidCompaction(String),
    /// Typed image references reached lowering without verified byte
    /// resolution.
    UnresolvedImageReference,
    /// The final serialized body exceeds the selected route limit.
    RequestTooLarge,
    PromptCacheSystemPromptRequired,
    StreamError(StreamFailure),
}

#[derive(Debug)]
struct StreamFailure {
    /// Display-only diagnosis from the same error envelope.
    live_detail: Option<RetryDetail>,
    retry: Option<RetryDecision>,
    failure_kind: Option<tau_proto::ProviderFailureKind>,
}

/// Closed outcome for an HTTP status or structured provider error identifier.
enum ErrorClassification {
    /// The same prompt must not be retried.
    Terminal(tau_proto::ProviderFailureKind),
    /// The scheduler may retry according to the typed class.
    Retry(RetryClass),
}

impl ErrorClassification {
    fn from_http_error(status: u16, body: &str) -> Self {
        serde_json::from_str(body)
            .ok()
            .and_then(|value| {
                CanonicalIdentifierFamily::from_http_envelope(&value)
                    .classified()
                    .and_then(classify_structured_identifier)
            })
            .unwrap_or_else(|| Self::from_numeric_status(status))
    }

    fn from_numeric_status(status: u16) -> Self {
        match status {
            401 | 403 => Self::Retry(RetryClass::Auth),
            408 | 425 => Self::Retry(RetryClass::Transport),
            429 => Self::Retry(RetryClass::Throttle),
            400..=499 => Self::Terminal(tau_proto::ProviderFailureKind::RequestRejected),
            500..=599 => Self::Retry(RetryClass::Overload),
            _ => Self::Retry(RetryClass::Unknown),
        }
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyResponse => write!(f, "provider returned an empty response"),
            Self::Outbound(error) => error.fmt(f),
            Self::HttpStatus(code, _) | Self::HttpStatusHinted(code, _, _) => {
                write!(f, "provider returned HTTP {code}")
            }
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Json(error) => write!(f, "JSON error: {error}"),
            Self::RepetitionDetected(repetition) => write!(f, "{repetition}"),
            Self::Canceled => write!(f, "cancelled by harness"),
            Self::UnsupportedToolType(tool_type) => {
                write!(f, "Chat Completions does not support {tool_type:?} tools")
            }
            Self::InvalidStream(reason) => f.write_str(reason),
            Self::UnknownFinishReason => {
                write!(f, "provider returned an unsupported finish reason")
            }
            Self::InvalidCompaction(message) => write!(f, "{message}"),
            Self::RequestTooLarge => {
                f.write_str("Chat Completions request exceeds the configured max_request_bytes")
            }
            Self::UnresolvedImageReference => {
                f.write_str("prepared image references must be resolved before provider submission")
            }
            Self::PromptCacheSystemPromptRequired => write!(
                f,
                "explicit OpenAI prompt caching requires a non-empty system prompt"
            ),
            Self::ExtraBodyCollision(field) => {
                write!(
                    f,
                    "extra_body conflicts with reserved request field `{field}`"
                )
            }
            Self::StreamError(_) => f.write_str("provider returned a streamed error"),
        }
    }
}

impl LlmError {
    fn into_retry_detail(self) -> Option<RetryDetail> {
        match self {
            Self::HttpStatus(_, body) | Self::HttpStatusHinted(_, body, _) => {
                RetryDetail::from_http(&body)
            }
            Self::StreamError(failure) => failure.live_detail,
            _ => None,
        }
    }

    fn retry_decision(&self) -> Option<RetryDecision> {
        match self {
            Self::RepetitionDetected(_)
            | Self::Canceled
            | Self::UnsupportedToolType(_)
            | Self::UnknownFinishReason
            | Self::InvalidStream(_)
            | Self::InvalidCompaction(_)
            | Self::RequestTooLarge
            | Self::UnresolvedImageReference
            | Self::PromptCacheSystemPromptRequired
            | Self::ExtraBodyCollision(_) => None,
            Self::StreamError(failure) => failure.retry.clone(),
            Self::Outbound(error) => Some(RetryDecision::new(outbound_retry_class(error.kind()))),
            Self::Io(_) => Some(RetryDecision::new(RetryClass::Transport)),
            Self::EmptyResponse | Self::Json(_) => Some(RetryDecision::new(RetryClass::Unknown)),
            Self::HttpStatus(code, body) => retry_decision_for_http_error(*code, body, None),
            Self::HttpStatusHinted(code, body, hint) => {
                retry_decision_for_http_error(*code, body, Some(*hint))
            }
        }
    }

    fn failure_kind(&self) -> Option<tau_proto::ProviderFailureKind> {
        match self {
            Self::HttpStatus(status, body) | Self::HttpStatusHinted(status, body, _) => {
                http_failure_kind(*status, body)
            }
            Self::ExtraBodyCollision(_)
            | Self::PromptCacheSystemPromptRequired
            | Self::UnresolvedImageReference
            | Self::InvalidCompaction(_) => Some(tau_proto::ProviderFailureKind::RequestRejected),
            Self::RequestTooLarge => Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge),
            Self::StreamError(failure) => failure.failure_kind,
            _ => None,
        }
    }
}

fn outbound_retry_class(kind: tau_provider::OutboundErrorKind) -> RetryClass {
    match kind {
        tau_provider::OutboundErrorKind::InvalidConfiguration
        | tau_provider::OutboundErrorKind::ProxyAuthentication => RetryClass::Auth,
        tau_provider::OutboundErrorKind::Transport
        | tau_provider::OutboundErrorKind::Deadline
        | tau_provider::OutboundErrorKind::Protocol => RetryClass::Transport,
    }
}

/// Classifies provider-authored HTTP failures for retry cadence.
///
/// Exact accepted canonical identifiers override status, then the closed status
/// table decides whether retrying unchanged input is permitted.
fn retry_decision_for_http_error(
    status: u16,
    body: &str,
    header_hint: Option<Duration>,
) -> Option<RetryDecision> {
    let ErrorClassification::Retry(class) = ErrorClassification::from_http_error(status, body)
    else {
        return None;
    };
    let body_hint = parse_json_reset_hint(body, SystemTime::now());
    Some(RetryDecision::new(class).with_retry_after(header_hint.into_iter().chain(body_hint).max()))
}

fn http_failure_kind(status: u16, body: &str) -> Option<tau_proto::ProviderFailureKind> {
    match ErrorClassification::from_http_error(status, body) {
        ErrorClassification::Terminal(failure_kind) => Some(failure_kind),
        ErrorClassification::Retry(_) => None,
    }
}

fn classify_structured_identifier(identifier: &str) -> Option<ErrorClassification> {
    if is_context_window_identifier(identifier) {
        Some(ErrorClassification::Terminal(
            tau_proto::ProviderFailureKind::ContextWindowExceeded,
        ))
    } else {
        let class = classify_error_code(identifier);
        (class != RetryClass::Unknown).then_some(ErrorClassification::Retry(class))
    }
}

/// Successful parsed result of one finite backend attempt.
#[derive(Debug)]
pub struct AttemptSuccess {
    /// Attempt correlation and backend reachability.
    pub facts: AttemptFacts,
    /// Parsed semantic output items in provider order.
    pub output_items: Vec<ContextItem>,
    /// Provider stop reason.
    pub stop_reason: ProviderStopReason,
    /// A length stop cut off a tool fragment before the tool name arrived.
    pub length_cut_off_unnamed_tool: bool,
    /// Provider token usage, when reported.
    pub usage: Option<ProviderTokenUsage>,
    /// Cumulative transport/semantic response bytes at completion.
    pub response_bytes_received: u64,
    /// Provider output indices parallel to `output_items`.
    output_indices: Vec<u32>,
    /// Exact parser-owned semantic timing qualification at terminal.
    has_timed_semantic_output: bool,
}

impl AttemptSuccess {
    /// Return whether parser state qualified for first-semantic-output timing.
    #[must_use]
    pub fn has_timed_semantic_output(&self) -> bool {
        self.has_timed_semantic_output
    }

    /// Visit the terminal display projection without cloning durable items.
    pub fn visit_display_output(&self, mut visit: impl FnMut(DisplayOutput<'_>)) {
        for (&output_index, item) in self.output_indices.iter().zip(&self.output_items) {
            match item {
                ContextItem::Message(message) => {
                    for part in &message.content {
                        if let ContentPart::Text { text } = part
                            && !text.is_empty()
                        {
                            visit(DisplayOutput {
                                output_index,
                                kind: DisplayOutputKind::Message,
                                text,
                                generation: DisplayGeneration::default(),
                            });
                        }
                    }
                }
                ContextItem::ReasoningText(reasoning) if !reasoning.text.is_empty() => {
                    visit(DisplayOutput {
                        output_index,
                        kind: DisplayOutputKind::Reasoning,
                        text: &reasoning.text,
                        generation: DisplayGeneration::default(),
                    });
                }
                _ => {}
            }
        }
    }
}

/// One materialized semantic item with its stable backend output index.
#[derive(Clone, Debug)]
pub struct AttemptOutputItem {
    /// Backend-owned output index, including earlier incomplete slots.
    pub output_index: u32,
    /// Current semantic item value for this slot.
    pub item: ContextItem,
    /// Display replacement generation for cursor-based transient sampling.
    pub display_generation: DisplayGeneration,
}

/// Opaque identity for one append-compatible display generation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DisplayGeneration(u64);

/// One borrowed display channel from accepted streaming state.
pub struct DisplayOutput<'a> {
    /// Stable provider output index.
    pub output_index: u32,
    /// Whether this channel is assistant text or full reasoning text.
    pub kind: DisplayOutputKind,
    /// Cumulative UTF-8 text accepted for this channel.
    pub text: &'a str,
    /// Replacement generation; Chat Completions channels are append-only.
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

/// Typed terminal backend failure.
#[derive(Debug)]
pub struct AttemptFailure {
    /// Attempt correlation and backend reachability.
    pub facts: AttemptFacts,
    /// Bounded safe diagnostic suitable for the final provider event.
    pub message: String,
    /// Durable closed failure category, when known.
    pub failure_kind: Option<tau_proto::ProviderFailureKind>,
    /// Stop reason distinguishing repetition from other failures.
    pub stop_reason: ProviderStopReason,
    /// Whether semantic model output was parsed before failure.
    pub progress: SemanticProgress,
}

/// Semantic progress observed during a finite attempt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SemanticProgress {
    /// No model-authored output was parsed.
    #[default]
    None,
    /// Model-authored text, reasoning, or tool data was parsed.
    Parsed,
}

/// Correlation and reachability facts for one finite Chat attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AttemptFacts {
    /// One-based scheduler attempt owning this finite operation.
    pub provider_attempt: tau_proto::ProviderAttempt,
    /// Number of actual request dispatches within the logical attempt.
    pub wire_dispatches: u64,
    /// Whether a request crossed the provider egress boundary.
    pub backend_reached: bool,
}

/// Typed lifecycle state owned by one finite Chat provider attempt.
struct ProviderAttemptContext {
    /// Operation whose policy consumes the normalized evidence.
    operation: tau_proto::PromptOperation,
    /// One-based scheduler attempt.
    provider_attempt: tau_proto::ProviderAttempt,
    /// Actual upstream request dispatches.
    wire_dispatches: Cell<u64>,
    /// Sticky parser-accepted semantic progress.
    progress: Cell<SemanticProgress>,
}

impl ProviderAttemptContext {
    /// Start one operation before provider egress.
    fn new(
        operation: tau_proto::PromptOperation,
        provider_attempt: tau_proto::ProviderAttempt,
    ) -> Self {
        Self {
            operation,
            provider_attempt,
            wire_dispatches: Cell::new(0),
            progress: Cell::new(SemanticProgress::None),
        }
    }

    /// Retain semantic progress monotonically.
    fn observe(&self, progress: SemanticProgress) {
        if progress == SemanticProgress::Parsed {
            self.progress.set(SemanticProgress::Parsed);
        }
    }

    /// Record one actual provider dispatch.
    fn dispatched(&self) {
        self.wire_dispatches
            .set(self.wire_dispatches.get().saturating_add(1));
    }

    /// Close immutable correlation and reachability facts.
    fn facts(&self) -> AttemptFacts {
        let wire_dispatches = self.wire_dispatches.get();
        AttemptFacts {
            provider_attempt: self.provider_attempt,
            wire_dispatches,
            backend_reached: wire_dispatches != 0,
        }
    }
}

/// Result of exactly one Chat Completions backend attempt.
#[derive(Debug)]
pub enum AttemptOutcome {
    /// The provider completed successfully.
    Completed(AttemptSuccess),
    /// The logical prompt remains pending for extension-owned scheduling.
    Retryable {
        /// Closed diagnosis for live retry status only.
        live_detail: Option<RetryDetail>,
        /// Response-local scalar evidence, never output or chaining authority.
        accounting: ResponseAccounting,
        /// Structured facts for extension-owned scheduling.
        decision: RetryDecision,
        /// Semantic progress parsed before the failure.
        progress: SemanticProgress,
        /// Attempt correlation and backend reachability.
        facts: AttemptFacts,
    },
    /// The harness canceled the active attempt.
    Canceled {
        /// Semantic progress parsed before cancellation.
        progress: SemanticProgress,
        /// Attempt correlation and backend reachability.
        facts: AttemptFacts,
    },
    /// The provider deterministically rejected the request or stream.
    Terminal(AttemptFailure),
}

/// Accounting observed within one finite response, independent of output.
#[derive(Clone, Default)]
pub struct ResponseAccounting {
    /// Normalized usage, absent when no valid counters were observed.
    pub usage: Option<ProviderTokenUsage>,
    /// Diagnostic completion identity, never a continuation anchor.
    pub provider_response_id: Option<String>,
}

impl std::fmt::Debug for ResponseAccounting {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ResponseAccounting(<redacted>)")
    }
}

/// Read-only accumulated progress exposed to the extension-owned sampler.
pub struct AttemptProgress<'a> {
    /// Prompt-local backend state borrowed only for the callback invocation.
    state: &'a StreamState,
}

impl AttemptProgress<'_> {
    /// Return the semantic output accumulated so far.
    #[must_use]
    pub fn materialize_output(&self) -> Vec<AttemptOutputItem> {
        self.state.indexed_output_items()
    }

    /// Visit cumulative display channels without cloning or parsing semantic
    /// output items.
    pub fn visit_display_output(&self, mut visit: impl FnMut(DisplayOutput<'_>)) {
        for (index, item) in self.state.output_items.iter().enumerate() {
            let (kind, text) = match item {
                OutputItemAccumulator::Message(text) => (DisplayOutputKind::Message, text),
                OutputItemAccumulator::Reasoning(text) => (DisplayOutputKind::Reasoning, text),
                OutputItemAccumulator::ToolCall(_) => continue,
            };
            if !text.is_empty() {
                visit(DisplayOutput {
                    output_index: index.try_into().unwrap_or(u32::MAX),
                    kind,
                    text,
                    generation: DisplayGeneration::default(),
                });
            }
        }
    }

    /// Return cumulative provider response bytes.
    #[must_use]
    pub fn response_bytes_received(&self) -> u64 {
        self.state.response_bytes_received()
    }

    /// Return whether any model-authored semantic bytes were parsed.
    #[must_use]
    pub fn semantic_progress(&self) -> SemanticProgress {
        self.state.semantic_progress
    }

    /// Return whether the accepted state contains output that qualifies for
    /// first-semantic-output timing.
    #[must_use]
    pub fn has_timed_semantic_output(&self) -> bool {
        self.state.has_timed_semantic_output()
    }
}

/// One synchronous observation from a finite Chat Completions attempt.
pub enum AttemptUpdate<'a> {
    /// The backend request is about to be sent for the first time.
    Dispatched(Instant),
    /// Accepted parser state changed or transport progress was observed.
    Progress(AttemptProgress<'a>),
}

/// Run exactly one finite provider attempt without event writes or retry
/// sleeps.
#[allow(clippy::too_many_arguments)]
pub fn run_attempt(
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    debug_provider_requests: bool,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    run_attempt_numbered(
        tau_proto::ProviderAttempt::ONE,
        prompt,
        config,
        model,
        debug_provider_requests,
        on_update,
        is_canceled,
        network,
    )
}

/// Run one finite provider attempt with scheduler-owned correlation.
#[allow(clippy::too_many_arguments)]
pub fn run_attempt_numbered(
    provider_attempt: tau_proto::ProviderAttempt,
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    debug_provider_requests: bool,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    run_attempt_with_diagnostics(
        provider_attempt,
        prompt,
        config,
        model,
        debug_provider_requests,
        CacheDiagnostics::Off,
        on_update,
        is_canceled,
        network,
    )
}

/// Run one finite attempt with independent scalar diagnostics. The existing
/// durable-session capture policy still controls persistence eligibility.
#[allow(clippy::too_many_arguments)]
pub fn run_attempt_with_diagnostics(
    provider_attempt: tau_proto::ProviderAttempt,
    prompt: &tau_proto::AgentPromptCreated,
    config: &AttemptConfig,
    model: &AttemptModel,
    debug_provider_requests: bool,
    cache_diagnostics: CacheDiagnostics,
    on_update: &mut impl FnMut(AttemptUpdate<'_>),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
) -> AttemptOutcome {
    let cache = cache_diagnostic::CacheAttempt::new(
        prompt,
        debug_provider_requests,
        cache_diagnostics,
        provider_attempt,
    )
    .map(Arc::new);
    let mut private_trace = private_trace::AttemptTrace::selected_for_capture(
        private_trace::Backend::ChatCompletions,
        private_trace::Transport::HttpSse,
        debug_provider_requests,
    );
    let attempt = ProviderAttemptContext::new(prompt.operation, provider_attempt);
    let accounting = Rc::new(path_std_cell::RefCell::new(ResponseAccounting::default()));
    debug_assert_eq!(attempt.operation, prompt.operation);
    let result = {
        let on_attempt_update = path_std_cell::RefCell::new(on_update);
        let mut on_state_update = |state: &StreamState| {
            let snapshot = AttemptProgress { state };
            attempt.observe(snapshot.semantic_progress());
            on_attempt_update.borrow_mut()(AttemptUpdate::Progress(snapshot));
        };
        let mut on_dispatched = |at| {
            attempt.dispatched();
            on_attempt_update.borrow_mut()(AttemptUpdate::Dispatched(at));
        };
        chat_completions_stream(
            provider_attempt,
            config,
            model,
            prompt,
            debug_provider_requests,
            &mut on_state_update,
            &mut on_dispatched,
            is_canceled,
            network,
            &mut private_trace,
            cache.as_ref(),
            Rc::clone(&accounting),
        )
    };
    let trace_outcome = match &result {
        Ok(_) => private_trace::Outcome::Completed,
        Err(LlmError::Canceled) => private_trace::Outcome::Canceled,
        Err(error) if error.retry_decision().is_some() => private_trace::Outcome::Retryable,
        Err(_) => private_trace::Outcome::Failed,
    };
    let mut outcome = finish_attempt_with_facts(result, attempt.progress.get(), attempt.facts());
    if let AttemptOutcome::Retryable {
        accounting: observed,
        ..
    } = &mut outcome
    {
        *observed = accounting.borrow().clone();
    }
    if let Some(cache) = &cache {
        cache.finish(&outcome);
    }
    if let Some(trace) = private_trace.take() {
        let timing = trace.finish_with_timing(trace_outcome);
        if debug_provider_requests {
            attempt_timing::submit_with(
                attempt_timing::CaptureMetadata {
                    session_id: &prompt.session_id,
                    agent_prompt_id: &prompt.agent_prompt_id,
                    model: model.id.as_str(),
                    profile: None,
                    operation: match prompt.operation {
                        tau_proto::PromptOperation::Inference => "inference",
                        tau_proto::PromptOperation::StandaloneCompaction => "compact",
                    },
                    logical_attempt: Some(u64::from(provider_attempt.get())),
                    attempt_id: cache.as_ref().map(|cache| cache.id().to_hex()),
                    final_wire_dispatch_index: (timing.dispatch_count > 0)
                        .then_some(u64::from(timing.dispatch_count)),
                    repair_reason: "none",
                    facts: attempt_timing::AttemptFacts {
                        max_output_tokens: Some(config.max_output_tokens),
                        tool_enabled: Some(!prompt.tools.is_empty()),
                        usage: match &outcome {
                            AttemptOutcome::Completed(success) => success
                                .usage
                                .as_ref()
                                .map(attempt_timing::ResponseUsage::from_provider),
                            _ => None,
                        },
                        response_mode: Some(match prompt.operation {
                            tau_proto::PromptOperation::Inference => {
                                attempt_timing::ResponseMode::Ordinary
                            }
                            tau_proto::PromptOperation::StandaloneCompaction => {
                                attempt_timing::ResponseMode::LocalSummary
                            }
                        }),
                        ..attempt_timing::AttemptFacts::default()
                    },
                },
                timing,
                submit_provider_capture,
            );
        }
    }
    outcome
}

#[cfg(test)]
fn finish_attempt(
    result: Result<StreamState, LlmError>,
    progress: SemanticProgress,
) -> AttemptOutcome {
    finish_attempt_with_facts(
        result,
        progress,
        AttemptFacts {
            provider_attempt: tau_proto::ProviderAttempt::ONE,
            wire_dispatches: 0,
            backend_reached: false,
        },
    )
}

fn finish_attempt_with_facts(
    result: Result<StreamState, LlmError>,
    progress: SemanticProgress,
    facts: AttemptFacts,
) -> AttemptOutcome {
    match result {
        Ok(state) => {
            let stop_reason = state.stop_reason();
            let length_cut_off_unnamed_tool = stop_reason == ProviderStopReason::Length
                && state.has_populated_unnamed_tool_call();
            let usage = state.usage();
            let response_bytes_received = state.response_bytes_received();
            let has_timed_semantic_output = state.has_timed_semantic_output();
            let (output_items, output_indices) = state.into_output_items();
            AttemptOutcome::Completed(AttemptSuccess {
                facts,
                output_items,
                stop_reason,
                length_cut_off_unnamed_tool,
                usage,
                response_bytes_received,
                output_indices,
                has_timed_semantic_output,
            })
        }
        Err(LlmError::Canceled) => AttemptOutcome::Canceled { progress, facts },
        Err(error) => match error.retry_decision() {
            Some(decision) => AttemptOutcome::Retryable {
                live_detail: error.into_retry_detail(),
                accounting: ResponseAccounting::default(),
                decision,
                progress,
                facts,
            },
            None => AttemptOutcome::Terminal(AttemptFailure {
                facts,
                message: bounded_provider_error(&format!("LLM error: {error}")),
                failure_kind: error.failure_kind(),
                stop_reason: if matches!(error, LlmError::RepetitionDetected(_)) {
                    ProviderStopReason::RepetitionDetected
                } else {
                    ProviderStopReason::Error
                },
                progress,
            }),
        },
    }
}

struct StreamState {
    /// Always-on scalar evidence surviving destruction of failed parser state.
    accounting: std::rc::Rc<path_std_cell::RefCell<ResponseAccounting>>,
    /// Bounded compatibility observations for this finite attempt.
    unknown: tau_provider::unknown_diagnostics::UnknownDiagnostics,
    /// Attempt-owned raw usage observer, independent of retained exact events.
    cache: Option<Arc<cache_diagnostic::CacheAttempt>>,
    text: String,
    thinking: String,
    output_items: Vec<OutputItemAccumulator>,
    pending_content: String,
    in_think_tag: bool,
    tool_call_output_indices: HashMap<usize, usize>,
    input_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_miss_tokens: Option<u64>,
    cache_usage: CacheUsageCompat,
    output_tokens: Option<u64>,
    /// Only an explicit finish freezes output and permits EOF without [DONE].
    observed_finish_reason: Option<ProviderStopReason>,
    /// An unindexed tool fragment is unambiguous only in a single-slot stream.
    used_implicit_tool_call_index: bool,
    repetition_guard: StreamRepetitionGuard,
    transport_response_bytes: u64,
    semantic_progress: SemanticProgress,
    /// Generation renewed by newly accepted assistant text, reasoning, or tool
    /// name/argument output, but not identifiers or transport-only events.
    semantic_progress_generation: u64,
    /// Exact synchronous acceptance time for the latest semantic generation.
    semantic_progress_at: Option<Instant>,
    /// Compact-only event validator, absent during ordinary inference.
    compact_validator: Option<compact_stream::CompactStreamValidator>,
}

impl StreamState {
    #[cfg(test)]
    fn new() -> Self {
        Self::new_with_cache_usage(CacheUsageCompat::None)
    }

    /// Construct empty parser state for an explicitly enabled cache schema.
    #[cfg(test)]
    fn new_with_cache_usage(cache_usage: CacheUsageCompat) -> Self {
        Self::new_for_attempt(cache_usage, None)
    }

    /// Construct parser state with an optional compact-only output validator.
    #[cfg(test)]
    fn new_for_attempt(
        cache_usage: CacheUsageCompat,
        compact_output_bytes: Option<tau_proto::ByteCount>,
    ) -> Self {
        Self::with_remaining_output(
            cache_usage,
            compact_output_bytes.map(|bytes| compact_stream::RemainingOutput::new(bytes.get())),
        )
    }

    fn with_remaining_output(
        cache_usage: CacheUsageCompat,
        compact_output_bytes: Option<compact_stream::RemainingOutput>,
    ) -> Self {
        Self {
            unknown: Default::default(),
            accounting: Default::default(),
            cache: None,
            text: String::new(),
            thinking: String::new(),
            output_items: Vec::new(),
            pending_content: String::new(),
            in_think_tag: false,
            tool_call_output_indices: HashMap::new(),
            input_tokens: None,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_miss_tokens: None,
            cache_usage,
            output_tokens: None,
            observed_finish_reason: None,
            used_implicit_tool_call_index: false,
            repetition_guard: StreamRepetitionGuard::new(),
            transport_response_bytes: 0,
            semantic_progress: SemanticProgress::None,
            semantic_progress_generation: 0,
            semantic_progress_at: None,
            compact_validator: compact_output_bytes
                .map(compact_stream::CompactStreamValidator::new),
        }
    }

    /// Validate a standalone compact response before releasing its parsed
    /// items.
    fn validate_compaction(mut self) -> Result<Self, LlmError> {
        if let Some(validator) = self.compact_validator.take() {
            validator.finish(&self)?;
        }
        Ok(self)
    }

    fn output_items(&self) -> Vec<ContextItem> {
        self.output_items
            .iter()
            .filter_map(OutputItemAccumulator::context_item)
            .collect()
    }

    fn indexed_output_items(&self) -> Vec<AttemptOutputItem> {
        #[cfg(test)]
        OUTPUT_MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
        self.output_items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                Some(AttemptOutputItem {
                    output_index: index.try_into().unwrap_or(u32::MAX),
                    item: item.context_item()?,
                    display_generation: DisplayGeneration::default(),
                })
            })
            .collect()
    }

    fn into_output_items(self) -> (Vec<ContextItem>, Vec<u32>) {
        let indexed = self
            .output_items
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| {
                Some((
                    index.try_into().unwrap_or(u32::MAX),
                    item.into_context_item()?,
                ))
            })
            .collect::<Vec<_>>();
        let (output_indices, output_items) = indexed.into_iter().unzip();
        (output_items, output_indices)
    }

    fn non_visible_output_bytes(&self) -> u64 {
        self.output_items
            .iter()
            .filter_map(|item| match item {
                OutputItemAccumulator::ToolCall(call) => Some(call.arguments.len() as u64),
                _ => None,
            })
            .sum()
    }

    fn response_bytes_received(&self) -> u64 {
        let visible_bytes = self
            .text
            .len()
            .saturating_add(self.thinking.len())
            .try_into()
            .unwrap_or(u64::MAX);
        let non_visible_bytes = self.non_visible_output_bytes();
        visible_bytes
            .saturating_add(non_visible_bytes)
            .max(self.transport_response_bytes)
    }

    fn has_timed_semantic_output(&self) -> bool {
        !self.text.is_empty()
            || !self.thinking.is_empty()
            || self.output_items.iter().any(|item| match item {
                OutputItemAccumulator::ToolCall(call) => {
                    !call.name.is_empty() || !call.arguments.is_empty()
                }
                OutputItemAccumulator::Message(text) | OutputItemAccumulator::Reasoning(text) => {
                    !text.is_empty()
                }
            })
    }

    fn record_transport_response_bytes(&mut self, bytes: usize) {
        self.transport_response_bytes = self
            .transport_response_bytes
            .saturating_add(bytes.try_into().unwrap_or(u64::MAX));
    }

    fn append_assistant_text_delta(&mut self, delta: &str) -> Result<(), LlmError> {
        if delta.is_empty() {
            return Ok(());
        }
        if let Some(validator) = &self.compact_validator {
            compact_stream::CompactStreamValidator::check_append(
                validator.limits.narrative,
                self.text.len(),
                delta.len(),
            )?;
        }
        self.semantic_progress = SemanticProgress::Parsed;
        let output_index = match self.output_items.last() {
            Some(OutputItemAccumulator::Message(_)) => self.output_items.len() - 1,
            _ => self.output_items.len(),
        };
        if let Some(repetition) = self
            .repetition_guard
            .push_delta(StreamRepetitionKey::AssistantText { output_index }, delta)
        {
            return Err(LlmError::RepetitionDetected(repetition));
        }
        self.text.push_str(delta);
        if let Some(OutputItemAccumulator::Message(text)) = self.output_items.last_mut() {
            text.push_str(delta);
        } else {
            self.output_items
                .push(OutputItemAccumulator::Message(delta.to_owned()));
        }
        self.record_deadline_semantic_progress();
        Ok(())
    }

    fn append_reasoning_delta(&mut self, delta: &str) -> Result<(), LlmError> {
        if delta.is_empty() {
            return Ok(());
        }
        if let Some(validator) = &self.compact_validator {
            compact_stream::CompactStreamValidator::check_append(
                validator.limits.reasoning,
                self.thinking.len(),
                delta.len(),
            )?;
        }
        self.semantic_progress = SemanticProgress::Parsed;
        let output_index = match self.output_items.last() {
            Some(OutputItemAccumulator::Reasoning(_)) => self.output_items.len() - 1,
            _ => self.output_items.len(),
        };
        if let Some(repetition) = self
            .repetition_guard
            .push_delta(StreamRepetitionKey::ReasoningText { output_index }, delta)
        {
            return Err(LlmError::RepetitionDetected(repetition));
        }
        self.thinking.push_str(delta);
        if let Some(OutputItemAccumulator::Reasoning(reasoning)) = self.output_items.last_mut() {
            reasoning.push_str(delta);
        } else {
            self.output_items
                .push(OutputItemAccumulator::Reasoning(delta.to_owned()));
        }
        self.record_deadline_semantic_progress();
        Ok(())
    }

    fn append_tool_arguments_delta(
        &mut self,
        stream_index: usize,
        delta: &str,
    ) -> Result<(), LlmError> {
        if !delta.is_empty() {
            self.semantic_progress = SemanticProgress::Parsed;
        }
        let output_index = *self
            .tool_call_output_indices
            .get(&stream_index)
            .unwrap_or(&self.output_items.len());
        if let Some(repetition) = self.repetition_guard.push_delta(
            StreamRepetitionKey::FunctionCallArguments { output_index },
            delta,
        ) {
            return Err(LlmError::RepetitionDetected(repetition));
        }
        self.tool_call_at_mut(stream_index)
            .arguments
            .push_str(delta);
        if !delta.is_empty() {
            self.record_deadline_semantic_progress();
        }
        Ok(())
    }

    /// Record exact semantic acceptance before any caller-controlled callback.
    fn record_deadline_semantic_progress(&mut self) {
        self.semantic_progress_generation = self.semantic_progress_generation.saturating_add(1);
        self.semantic_progress_at = Some(request_now());
    }

    fn tool_call_at_mut(&mut self, stream_index: usize) -> &mut ToolCallAccumulator {
        let output_index = *self
            .tool_call_output_indices
            .entry(stream_index)
            .or_insert_with(|| {
                let output_index = self.output_items.len();
                self.output_items.push(OutputItemAccumulator::ToolCall(
                    ToolCallAccumulator::default(),
                ));
                output_index
            });
        let OutputItemAccumulator::ToolCall(call) = &mut self.output_items[output_index] else {
            unreachable!("tool-call slot was just initialized");
        };
        call
    }

    fn usage(&self) -> Option<ProviderTokenUsage> {
        if self.input_tokens.is_none()
            && self.cached_tokens.is_none()
            && self.output_tokens.is_none()
        {
            return None;
        }
        let input = self.input_tokens.unwrap_or(0);
        let cached = self.cached_tokens.unwrap_or(0).min(input);
        let output = self.output_tokens.unwrap_or(0);
        let cache = normalize_cache_usage(
            self.cache_usage,
            input,
            self.cached_tokens,
            self.cache_write_tokens,
            self.cache_miss_tokens,
        );
        Some(ProviderTokenUsage {
            model: None,
            prompt_sent_tokens: input,
            prompt_cached_tokens: cached,
            prompt_cache_read_ceiling_tokens: None,
            cache,
            response_received_tokens: output,
        })
    }

    fn stop_reason(&self) -> ProviderStopReason {
        self.observed_finish_reason
            .unwrap_or(ProviderStopReason::EndTurn)
    }

    fn has_populated_unnamed_tool_call(&self) -> bool {
        self.output_items.iter().any(|item| {
            matches!(
                item,
                OutputItemAccumulator::ToolCall(call)
                    if call.name.is_empty() && (!call.id.is_empty() || !call.arguments.is_empty())
            )
        })
    }

    fn check_eof(&self, tail_done: bool) -> Result<(), LlmError> {
        // Local summaries enforce their own, stricter terminal contract.
        if self.compact_validator.is_none() && !tail_done && self.observed_finish_reason.is_none() {
            return Err(LlmError::Io(path_std_io::Error::new(
                path_std_io::ErrorKind::UnexpectedEof,
                "provider stream ended before completion",
            )));
        }
        Ok(())
    }

    fn has_output_items(&self) -> bool {
        self.output_items.iter().any(|item| match item {
            OutputItemAccumulator::Message(text) => !text.is_empty(),
            OutputItemAccumulator::Reasoning(reasoning) => !reasoning.is_empty(),
            OutputItemAccumulator::ToolCall(call) => !call.name.is_empty(),
        })
    }

    fn is_empty_end_turn(&self) -> bool {
        self.stop_reason() == ProviderStopReason::EndTurn && !self.has_output_items()
    }
}

enum OutputItemAccumulator {
    Message(String),
    Reasoning(String),
    ToolCall(ToolCallAccumulator),
}

impl OutputItemAccumulator {
    fn context_item(&self) -> Option<ContextItem> {
        match self {
            Self::Message(text) => (!text.is_empty()).then(|| assistant_text_item(text.clone())),
            Self::Reasoning(reasoning) => reasoning_text_context_item(reasoning),
            Self::ToolCall(call) => call.context_item(),
        }
    }

    fn into_context_item(self) -> Option<ContextItem> {
        match self {
            Self::Message(text) => (!text.is_empty()).then(|| assistant_text_item(text)),
            Self::Reasoning(reasoning) => (!reasoning.is_empty()).then_some({
                ContextItem::ReasoningText(ReasoningTextItem {
                    kind: ReasoningTextKind::Full,
                    text: reasoning,
                })
            }),
            Self::ToolCall(call) => call.into_context_item(),
        }
    }
}

#[derive(Default)]
struct ToolCallAccumulator {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCallAccumulator {
    fn context_item(&self) -> Option<ContextItem> {
        if self.name.is_empty() {
            return None;
        }
        Some(ContextItem::ToolCall(ToolCallItem {
            call_id: self.id.clone().into(),
            name: tau_proto::ToolName::new(self.name.clone()),
            tool_type: ToolType::Function,
            arguments: serde_json::from_str::<serde_json::Value>(&self.arguments)
                .map(|value| json_to_cbor(&value))
                .unwrap_or(tau_proto::CborValue::Null),
            raw_arguments_json: Some(self.arguments.clone()),
            responses_envelope: None,
        }))
    }

    fn into_context_item(self) -> Option<ContextItem> {
        if self.name.is_empty() {
            return None;
        }
        Some(ContextItem::ToolCall(ToolCallItem {
            call_id: self.id.into(),
            name: tau_proto::ToolName::new(self.name),
            tool_type: ToolType::Function,
            arguments: serde_json::from_str::<serde_json::Value>(&self.arguments)
                .map(|value| json_to_cbor(&value))
                .unwrap_or(tau_proto::CborValue::Null),
            raw_arguments_json: Some(self.arguments),
            responses_envelope: None,
        }))
    }
}

#[cfg(test)]
fn read_chat_stream_body(
    mut reader: impl Read,
    state: &mut StreamState,
    raw_events: &mut DebugEventCapture,
    agent_prompt_id: &tau_proto::AgentPromptId,
    on_update: &mut impl FnMut(&StreamState),
    is_canceled: &mut impl FnMut() -> bool,
) -> Result<(), LlmError> {
    let mut buffer = [0; 8192];
    let mut pending = Vec::new();
    let mut deadlines = RequestDeadlines::new(request_now(), DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS);
    loop {
        if is_canceled() {
            return Err(LlmError::Canceled);
        }
        match reader.read(&mut buffer) {
            Ok(0) => {
                let tail_done = apply_pending_sse_line(
                    &mut pending,
                    state,
                    raw_events,
                    agent_prompt_id,
                    on_update,
                )?;
                return state.check_eof(tail_done);
            }
            Ok(bytes) => {
                let outcome = process_stream_chunk(
                    &buffer[..bytes],
                    &mut pending,
                    state,
                    raw_events,
                    agent_prompt_id,
                    on_update,
                )?;
                deadlines.observe(state);
                if outcome.done {
                    return Ok(());
                }
                if deadlines.expired(request_now()) {
                    return Err(LlmError::Io(path_std_io::Error::new(
                        path_std_io::ErrorKind::TimedOut,
                        "provider stream deadline exceeded",
                    )));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                if deadlines.expired(request_now()) {
                    return Err(LlmError::Io(path_std_io::Error::new(
                        path_std_io::ErrorKind::TimedOut,
                        "provider stream deadline exceeded",
                    )));
                }
            }
            Err(error) => return Err(LlmError::Io(error)),
        }
    }
}

/// Terminal-marker and provider-data observations from parsed SSE chunk bytes.
struct SseChunkOutcome {
    /// Whether the current chunk carries the terminal SSE marker.
    done: bool,
    /// Whether the current chunk contains a provider `data:` field.
    #[cfg_attr(not(test), allow(dead_code))]
    provider_event: bool,
}

fn process_stream_chunk(
    bytes: &[u8],
    pending: &mut Vec<u8>,
    state: &mut StreamState,
    raw_events: &mut DebugEventCapture,
    agent_prompt_id: &tau_proto::AgentPromptId,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<SseChunkOutcome, LlmError> {
    state.record_transport_response_bytes(bytes.len());
    if state.transport_response_bytes > MAX_RESPONSE_BYTES {
        return Err(LlmError::Io(path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            "provider response exceeds byte limit",
        )));
    }
    pending.extend_from_slice(bytes);
    let lines = take_complete_sse_lines(pending)?;
    let outcome = apply_chat_stream_lines(&lines, state, raw_events, agent_prompt_id, on_update)?;
    on_update(state);
    Ok(outcome)
}

fn take_complete_sse_lines(pending: &mut Vec<u8>) -> Result<Vec<u8>, LlmError> {
    let complete_len = pending
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let has_oversized_complete_line = pending[..complete_len]
        .split_inclusive(|byte| *byte == b'\n')
        .any(|line| {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            MAX_SSE_LINE_BYTES < line.len()
        });
    if has_oversized_complete_line
        || MAX_SSE_LINE_BYTES < pending.len().saturating_sub(complete_len)
    {
        return Err(LlmError::Io(path_std_io::Error::new(
            path_std_io::ErrorKind::InvalidData,
            "provider SSE line exceeds limit",
        )));
    }
    if complete_len == 0 {
        return Ok(Vec::new());
    }
    let mut lines = std::mem::take(pending);
    *pending = lines.split_off(complete_len);
    Ok(lines)
}

fn sse_line_data(line: &[u8]) -> Option<&[u8]> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let data = line.strip_prefix(b"data:")?;
    Some(data.strip_prefix(b" ").unwrap_or(data))
}

fn apply_pending_sse_line(
    pending: &mut Vec<u8>,
    state: &mut StreamState,
    raw_events: &mut DebugEventCapture,
    agent_prompt_id: &tau_proto::AgentPromptId,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<bool, LlmError> {
    if pending.is_empty() {
        return Ok(false);
    }
    let line = std::mem::take(pending);
    let outcome = apply_chat_stream_lines(&line, state, raw_events, agent_prompt_id, on_update)?;
    Ok(outcome.done)
}

fn apply_chat_stream_lines(
    lines: &[u8],
    state: &mut StreamState,
    raw_events: &mut DebugEventCapture,
    agent_prompt_id: &tau_proto::AgentPromptId,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<SseChunkOutcome, LlmError> {
    let mut provider_event = false;
    for line in lines.split_inclusive(|byte| *byte == b'\n') {
        let Some(data) = sse_line_data(line) else {
            continue;
        };
        provider_event = true;
        if data == b"[DONE]" {
            return Ok(SseChunkOutcome {
                done: true,
                provider_event,
            });
        }
        let data = String::from_utf8_lossy(data);
        let event: serde_json::Value =
            serde_json::from_str(data.as_ref()).map_err(LlmError::Json)?;
        raw_events.record(&event, agent_prompt_id);
        apply_event(state, &event, on_update)?;
    }
    Ok(SseChunkOutcome {
        done: false,
        provider_event,
    })
}

#[allow(clippy::too_many_arguments)] // Dispatch and state callbacks have distinct timing ownership.
fn chat_completions_stream(
    provider_attempt: tau_proto::ProviderAttempt,
    provider: &AttemptConfig,
    model: &AttemptModel,
    prompt: &tau_proto::AgentPromptCreated,
    debug_provider_requests: bool,
    on_update: &mut impl FnMut(&StreamState),
    on_dispatched: &mut impl FnMut(Instant),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    private_trace: &mut Option<private_trace::AttemptTrace>,
    cache: Option<&Arc<cache_diagnostic::CacheAttempt>>,
    accounting: std::rc::Rc<path_std_cell::RefCell<ResponseAccounting>>,
) -> Result<StreamState, LlmError> {
    let debug_provider_requests = debug_capture_enabled_for_prompt(prompt, debug_provider_requests);
    if is_canceled() {
        return Err(LlmError::Canceled);
    }
    let url = format!(
        "{}/chat/completions",
        provider.base_url.trim_end_matches('/')
    );
    let body = try_build_request(provider, model, prompt)?;
    if let Some(trace) = private_trace.as_mut() {
        trace.lowering_finished();
    }
    let serialization_started = private_trace::started(private_trace);
    let body_str = body.wire_json(model.image_limits)?;
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), serialization_started) {
        trace.serialization_finished(started, body_str.len());
    }
    let runtime = path_tokio_runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(LlmError::Io)?;
    let request_bytes = body_str.len();
    let dispatched = Cell::new(false);
    let mut on_wire_dispatch = |at| {
        dispatched.set(true);
        if let Some(cache) = cache {
            cache.dispatch(prompt, provider, model, &body, request_bytes);
        }
        // The standalone compactor transaction deliberately persists only its
        // accepted checkpoint. Debug capture remains private observability.
        maybe_debug_submit_provider_request(
            prompt,
            model,
            debug_provider_requests,
            &body,
            provider_attempt,
            cache.map_or_else(|| 1.into(), |cache| cache.correlation()),
        );
        on_dispatched(at);
    };
    let result = runtime.block_on(chat_completions_stream_async(
        AsyncAttemptContext {
            remaining_output: body.remaining_output,
            accounting,
            url: &url,
            provider,
            body: body_str,
            prompt,
            capture_raw_events: debug_provider_requests,
            cache: cache.cloned(),
        },
        on_update,
        &mut on_wire_dispatch,
        is_canceled,
        network,
        private_trace,
    ));
    let (mut state, raw_events) = match result {
        Ok(success) => success,
        Err(error) => {
            finalize_provider_capture(
                prompt,
                model,
                debug_provider_requests,
                provider_attempt,
                dispatched
                    .get()
                    .then(|| cache.map_or_else(|| 1.into(), |cache| cache.correlation())),
                &error,
            );
            return Err(error);
        }
    };
    flush_pending_content(&mut state, on_update)?;
    maybe_debug_submit_captured_provider_response(
        prompt,
        model,
        debug_provider_requests,
        &state,
        &raw_events,
        provider_attempt,
        cache.map_or_else(|| 1.into(), |cache| cache.correlation()),
    );
    // Local-summary nonemptiness belongs to the extension, which can assemble
    // retained continuation fragments before classifying a clean empty tail.
    let is_compaction = state.compact_validator.is_some();
    let state = state.validate_compaction()?;
    if is_compaction {
        Ok(state)
    } else {
        if state.stop_reason() != ProviderStopReason::Length
            && state.has_populated_unnamed_tool_call()
        {
            return Err(LlmError::InvalidStream(
                "provider returned an unnamed tool call",
            ));
        }
        ensure_non_empty_end_turn(state)
    }
}

fn debug_capture_enabled_for_prompt(
    _prompt: &tau_proto::AgentPromptCreated,
    configured: bool,
) -> bool {
    configured
}

struct AsyncAttemptContext<'a> {
    /// Limits computed before wire dispatch.
    remaining_output: Option<compact_stream::RemainingOutput>,
    /// Attempt-local scalar observer, independent of optional diagnostics.
    accounting: std::rc::Rc<path_std_cell::RefCell<ResponseAccounting>>,
    /// Private raw usage observer retained across later stream failure.
    cache: Option<Arc<cache_diagnostic::CacheAttempt>>,
    /// Fully resolved Chat Completions endpoint.
    url: &'a str,
    /// Mutable-profile values resolved for this attempt.
    provider: &'a AttemptConfig,
    /// Serialized request body transferred into reqwest without another copy.
    body: String,
    /// Logical prompt used for diagnostics.
    prompt: &'a tau_proto::AgentPromptCreated,
    /// Whether this attempt should retain raw events for private debug capture.
    capture_raw_events: bool,
}

/// Recheck cancellation before classifying a dispatched request deadline.
fn ensure_request_active(
    deadlines: &RequestDeadlines,
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    url: &str,
    phase: tau_provider::OutboundPhase,
) -> Result<(), LlmError> {
    if is_canceled() {
        return Err(LlmError::Canceled);
    }
    if deadlines.expired(request_now()) {
        return Err(LlmError::Outbound(network.deadline_error(url, phase)));
    }
    Ok(())
}

async fn chat_completions_stream_async(
    context: AsyncAttemptContext<'_>,
    on_update: &mut impl FnMut(&StreamState),
    on_dispatched: &mut impl FnMut(Instant),
    is_canceled: &mut impl FnMut() -> bool,
    network: &tau_provider::OutboundNetworkPolicy,
    private_trace: &mut Option<private_trace::AttemptTrace>,
) -> Result<(StreamState, DebugEventCapture), LlmError> {
    let socket_policy = context
        .provider
        .unix_socket
        .clone()
        .map(tau_provider::OutboundNetworkPolicy::for_unix_socket);
    let network = socket_policy.as_ref().unwrap_or(network);
    let client = network
        .client_for(context.url)
        .map_err(LlmError::Outbound)?;
    let mut request = client
        .post(context.url)
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(context.body);
    if !context.provider.api_key.trim().is_empty() {
        request = request.bearer_auth(&context.provider.api_key);
    }
    let mut send = Box::pin(request.send());
    if is_canceled() {
        return Err(LlmError::Canceled);
    }
    let dispatched_at = request_now();
    if let Some(trace) = private_trace.as_mut() {
        trace.record_dispatch();
    }
    on_dispatched(dispatched_at);
    let mut request_deadlines = RequestDeadlines::new(
        dispatched_at,
        context.provider.application_idle_timeout_secs,
    );
    let mut response = loop {
        let now = request_now();
        let polled = tokio::time::timeout(request_deadlines.poll_timeout(now), &mut send).await;
        ensure_request_active(
            &request_deadlines,
            is_canceled,
            network,
            context.url,
            tau_provider::OutboundPhase::Request,
        )?;
        if let Ok(result) = polled {
            break result.map_err(|error| {
                LlmError::Outbound(network.reqwest_error(
                    context.url,
                    tau_provider::OutboundPhase::Request,
                    &error,
                ))
            })?;
        }
    };
    if !response.status().is_success() {
        let code = response.status().as_u16();
        if let Some(error) = network.proxy_response_error(context.url, code) {
            return Err(LlmError::Outbound(error));
        }
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| parse_retry_after(value, SystemTime::now()));
        let mut bytes = Vec::new();
        while bytes.len() < MAX_HTTP_ERROR_BODY_BYTES as usize {
            ensure_request_active(
                &request_deadlines,
                is_canceled,
                network,
                context.url,
                tau_provider::OutboundPhase::Body,
            )?;
            let now = request_now();
            let polled =
                tokio::time::timeout(request_deadlines.poll_timeout(now), response.chunk()).await;
            ensure_request_active(
                &request_deadlines,
                is_canceled,
                network,
                context.url,
                tau_provider::OutboundPhase::Body,
            )?;
            match polled {
                Ok(Ok(Some(chunk))) => {
                    let remaining = MAX_HTTP_ERROR_BODY_BYTES as usize - bytes.len();
                    bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                }
                Ok(Ok(None)) => break,
                Ok(Err(error)) => {
                    return Err(LlmError::Outbound(network.reqwest_error(
                        context.url,
                        tau_provider::OutboundPhase::Body,
                        &error,
                    )));
                }
                Err(_) => {}
            }
        }
        ensure_request_active(
            &request_deadlines,
            is_canceled,
            network,
            context.url,
            tau_provider::OutboundPhase::Body,
        )?;
        let body = String::from_utf8_lossy(&bytes).into_owned();
        return Err(match retry_after {
            Some(delay) => LlmError::HttpStatusHinted(code, body, delay),
            None => LlmError::HttpStatus(code, body),
        });
    }
    let mut state = StreamState::with_remaining_output(
        context.provider.compat.cache_usage,
        context.remaining_output,
    );
    state.cache = context.cache;
    state.accounting = context.accounting;
    let mut raw_events = DebugEventCapture::new(context.capture_raw_events);
    let mut pending = Vec::new();
    loop {
        ensure_request_active(
            &request_deadlines,
            is_canceled,
            network,
            context.url,
            tau_provider::OutboundPhase::Body,
        )?;
        let now = request_now();
        let polled =
            tokio::time::timeout(request_deadlines.poll_timeout(now), response.chunk()).await;
        ensure_request_active(
            &request_deadlines,
            is_canceled,
            network,
            context.url,
            tau_provider::OutboundPhase::Body,
        )?;
        match polled {
            Ok(Ok(Some(chunk))) => {
                if let Some(trace) = private_trace.as_mut() {
                    trace.first_input(chunk.len());
                }
                let mut boundary_error = None;
                let decode_started = private_trace::started(private_trace);
                let mut callback_elapsed = private_trace.as_ref().map(|_| Duration::ZERO);
                let parsed = {
                    let mut on_parser_update = |state: &StreamState| {
                        if boundary_error.is_some() {
                            return;
                        }
                        if state.has_timed_semantic_output()
                            && let Some(trace) = private_trace.as_mut()
                        {
                            trace.semantic_qualified();
                        }
                        let callback_started = private_trace::started(private_trace);
                        on_update(state);
                        if let (Some(elapsed), Some(started)) =
                            (callback_elapsed.as_mut(), callback_started)
                        {
                            *elapsed = elapsed.saturating_add(started.elapsed());
                        }
                        request_deadlines.observe(state);
                        boundary_error = ensure_request_active(
                            &request_deadlines,
                            is_canceled,
                            network,
                            context.url,
                            tau_provider::OutboundPhase::Body,
                        )
                        .err();
                    };
                    process_stream_chunk(
                        &chunk,
                        &mut pending,
                        &mut state,
                        &mut raw_events,
                        &context.prompt.agent_prompt_id,
                        &mut on_parser_update,
                    )
                };
                if let (Some(trace), Some(started)) = (private_trace.as_mut(), decode_started) {
                    trace.decoded_excluding(started, callback_elapsed.unwrap_or_default(), false);
                }
                if let Some(error) = boundary_error {
                    return Err(error);
                }
                request_deadlines.observe(&state);
                ensure_request_active(
                    &request_deadlines,
                    is_canceled,
                    network,
                    context.url,
                    tau_provider::OutboundPhase::Body,
                )?;
                let outcome = parsed?;
                if let Some(trace) = private_trace.as_mut() {
                    trace.associated_event();
                }
                if outcome.done {
                    if let Some(trace) = private_trace.as_mut() {
                        trace.terminal();
                    }
                    return Ok((state, raw_events));
                }
            }
            Ok(Ok(None)) => {
                let mut boundary_error = None;
                let decode_started = private_trace::started(private_trace);
                let mut callback_elapsed = private_trace.as_ref().map(|_| Duration::ZERO);
                let parsed = {
                    let mut on_parser_update = |state: &StreamState| {
                        if boundary_error.is_some() {
                            return;
                        }
                        if state.has_timed_semantic_output()
                            && let Some(trace) = private_trace.as_mut()
                        {
                            trace.semantic_qualified();
                        }
                        let callback_started = private_trace::started(private_trace);
                        on_update(state);
                        if let (Some(elapsed), Some(started)) =
                            (callback_elapsed.as_mut(), callback_started)
                        {
                            *elapsed = elapsed.saturating_add(started.elapsed());
                        }
                        request_deadlines.observe(state);
                        boundary_error = ensure_request_active(
                            &request_deadlines,
                            is_canceled,
                            network,
                            context.url,
                            tau_provider::OutboundPhase::Body,
                        )
                        .err();
                    };
                    apply_pending_sse_line(
                        &mut pending,
                        &mut state,
                        &mut raw_events,
                        &context.prompt.agent_prompt_id,
                        &mut on_parser_update,
                    )
                };
                if let (Some(trace), Some(started)) = (private_trace.as_mut(), decode_started) {
                    trace.decoded_excluding(started, callback_elapsed.unwrap_or_default(), false);
                }
                if let Some(error) = boundary_error {
                    return Err(error);
                }
                request_deadlines.observe(&state);
                ensure_request_active(
                    &request_deadlines,
                    is_canceled,
                    network,
                    context.url,
                    tau_provider::OutboundPhase::Body,
                )?;
                state.check_eof(parsed?)?;
                return Ok((state, raw_events));
            }
            Ok(Err(error)) => {
                return Err(LlmError::Outbound(network.reqwest_error(
                    context.url,
                    tau_provider::OutboundPhase::Body,
                    &error,
                )));
            }
            Err(_) => {}
        }
    }
}

fn ensure_non_empty_end_turn(state: StreamState) -> Result<StreamState, LlmError> {
    if state.is_empty_end_turn() {
        Err(LlmError::EmptyResponse)
    } else {
        Ok(state)
    }
}

#[derive(Serialize)]
struct ChatRequest {
    /// Local parser authority, never serialized to the provider.
    #[serde(skip)]
    remaining_output: Option<compact_stream::RemainingOutput>,
    /// Omit on tool-bearing requests, compaction and ordinary text prompts.
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<serde_json::Value>,
    model: String,
    messages: Vec<serde_json::Value>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<serde_json::Value>,
    /// Renference constraints apply to generated argument values, not history.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_argument_grammars: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    /// OpenAI cache mode and lifetime selected for this public route.
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_options: Option<PromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(flatten)]
    extra_body: BTreeMap<String, serde_json::Value>,
}

impl ChatRequest {
    /// Enforce the byte limit on the exact transport body, even on text-only
    /// turns.
    fn wire_json(&self, limits: Option<ImageLimits>) -> Result<String, LlmError> {
        let body = serde_json::to_string(self).map_err(LlmError::Json)?;
        if limits.is_some_and(|limits| body.len() > limits.max_request_bytes.get() as usize) {
            return Err(LlmError::RequestTooLarge);
        }
        Ok(body)
    }
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

/// OpenAI cache options emitted for this public route.
#[derive(Serialize)]
struct PromptCacheOptions {
    /// Explicit or implicit cache breakpoint selection.
    mode: &'static str,
    /// Current OpenAI minimum cache lifetime.
    ttl: &'static str,
}

fn try_build_request(
    provider: &AttemptConfig,
    model: &AttemptModel,
    prompt: &tau_proto::AgentPromptCreated,
) -> Result<ChatRequest, LlmError> {
    if model.supports_image_tool_results && prompt.has_image_references() {
        return Err(LlmError::UnresolvedImageReference);
    }
    validate_extra_body(&provider.extra_body)?;
    if provider.compat.json_schema && provider.extra_body.contains_key("response_format") {
        return Err(LlmError::ExtraBodyCollision("response_format".to_owned()));
    }
    let summary_config = (prompt.operation == tau_proto::PromptOperation::StandaloneCompaction)
        .then(|| {
            provider.local_summary_compaction.ok_or_else(|| {
                LlmError::InvalidCompaction(format!(
                    "standalone compaction is not configured for Chat Completions model `{}`; \
                     configure `local_summary_compaction` for this model",
                    model.id
                ))
            })
        })
        .transpose()?;
    let explicit_system_prompt = provider
        .compat
        .prompt_cache
        .is_some_and(|cache| cache.mode == PromptCacheMode::Explicit);
    if explicit_system_prompt && prompt.system_prompt.trim().is_empty() {
        return Err(LlmError::PromptCacheSystemPromptRequired);
    }
    let mut context = prompt.context.clone();
    if summary_config.is_some() {
        tau_provider::local_summary_compaction::replace_trailing_trigger_at(
            &mut context,
            prompt.summary_time.unwrap_or_default(),
        )
        .map_err(|error| LlmError::InvalidCompaction(error.to_owned()))?;
    }
    // Validation above establishes one trailing trigger on summary requests.
    let prefix_len = context.blocks.len() - usize::from(summary_config.is_some());
    let mut remaining_output = summary_config
        .map(|config| compact_stream::RemainingOutput::new(config.max_output_bytes()));
    if !prompt.local_summary_continuation.is_empty() {
        let Some(remaining) = &mut remaining_output else {
            return Err(LlmError::InvalidCompaction(
                "summary continuation requires standalone compaction".to_owned(),
            ));
        };
        for step in &prompt.local_summary_continuation {
            if step.steer != tau_proto::local_summary_continuation_steer_at(step.recorded_at) {
                return Err(LlmError::InvalidCompaction(
                    "summary continuation has an invalid steer".to_owned(),
                ));
            }
            let (text, reasoning) =
                tau_proto::local_summary_output_parts(&step.response.output_items)
                    .map_err(|error| LlmError::InvalidCompaction(error.to_owned()))?;
            remaining.retain(text.len(), reasoning)?;
            context
                .blocks
                .push(tau_proto::ContextBlock::AssistantResponse(
                    step.response.clone(),
                ));
            context.blocks.push(tau_proto::ContextBlock::UserInput(
                tau_proto::local_summary_continuation_model_steer_at(step.recorded_at),
            ));
        }
    }
    let mut messages = Vec::new();
    if !prompt.system_prompt.trim().is_empty() {
        messages.push(serde_json::json!({
            "role": "system",
            "content": if explicit_system_prompt {
                serde_json::json!([{
                    "type": "text",
                    "text": prompt.system_prompt,
                    "prompt_cache_breakpoint": {"mode": "explicit"},
                }])
            } else {
                serde_json::json!(prompt.system_prompt)
            },
        }));
    }
    if provider.compat.single_initial_system_message {
        // Preserve scoped instruction order; never hoist it into the permanent
        // prefix. This request-local fallback leaves canonical roles intact.
        for block in &mut context.blocks {
            if let tau_proto::ContextBlock::UserInput(input) = block {
                for item in &mut input.items {
                    if let ContextItem::Message(message) = item
                        && matches!(message.role, ContextRole::System | ContextRole::Developer)
                    {
                        message.role = ContextRole::User;
                    }
                }
            }
        }
    }
    let mut image_budget =
        ImageRequestBudget::new(model.supports_image_tool_results, model.image_limits);
    let (prefix, summary_suffix) = context.blocks.split_at(prefix_len);
    for block in prefix {
        append_context_block(
            block,
            provider.compat.reasoning_replay,
            &mut image_budget,
            &mut messages,
        );
    }
    let mut tools = prompt
        .tools
        .iter()
        .map(convert_tool_definition)
        .collect::<Result<Vec<_>, _>>()?;
    let tool_argument_grammars = scheme_exec_grammar(provider, prompt, &mut tools);
    let tool_choice = match (
        provider.compat.tool_choice,
        prompt.tool_choice,
        tools.is_empty(),
    ) {
        (true, ToolChoice::None, _) => Some("none"),
        (true, ToolChoice::Auto, false) => Some("auto"),
        (true, ToolChoice::Auto, true) | (false, ToolChoice::Auto, _) => None,
        (false, ToolChoice::None, _) => {
            tools.clear();
            None
        }
    };
    let ordinary = provider.ordinary_image_policy.as_ref();
    let (max_tokens, max_completion_tokens) = output_token_cap_fields(
        provider.compat.max_completion_tokens,
        ordinary.map_or(provider.max_output_tokens, |policy| {
            policy.max_output_tokens
        }),
    );
    let mut request = ChatRequest {
        remaining_output,
        response_format: response_format::for_prompt(&provider.compat, prompt),
        model: model.id.as_str().to_owned(),
        messages,
        stream: true,
        stream_options: provider.compat.stream_options.then_some(StreamOptions {
            include_usage: true,
        }),
        parallel_tool_calls: (provider.compat.parallel_tool_calls && !tools.is_empty())
            .then_some(true),
        prompt_cache_key: provider
            .compat
            .prompt_cache
            .is_some()
            .then(|| format!("tau:{}", prompt.agent_id)),
        prompt_cache_options: provider
            .compat
            .prompt_cache
            .map(|cache| PromptCacheOptions {
                mode: cache.mode.wire(),
                ttl: cache.ttl.wire(),
            }),
        reasoning_effort: provider.compat.reasoning_effort.and_then(|wire| {
            prompt
                .model_params
                .effort
                .effective
                .selector()
                .map(|effort| effort_wire(effort, wire))
        }),
        max_tokens,
        max_completion_tokens,
        extra_body: ordinary
            .map_or(&provider.extra_body, |policy| &policy.extra_body)
            .clone(),
        tools,
        tool_argument_grammars,
        tool_choice,
    };
    if let Some(route) = image_budget.route.take() {
        route.fill(&mut request, &mut image_budget)?;
    }
    // SPEC-compaction-and-context-recovery: never evict a warmed image
    // to fit a summary suffix. Final wire overflow signals capacity retreat.
    if let Some(summary) = summary_config {
        // The grammar counts toward ordinary image selection, but a local
        // summary never generates tool arguments.
        request.tool_argument_grammars = None;
        (request.max_tokens, request.max_completion_tokens) = output_token_cap_fields(
            provider.compat.max_completion_tokens,
            summary
                .max_output_tokens()
                .unwrap_or(provider.max_output_tokens),
        );
        if ordinary.is_some() {
            request.extra_body = provider.extra_body.clone();
        }
        for block in summary_suffix {
            append_context_block(
                block,
                provider.compat.reasoning_replay,
                &mut image_budget,
                &mut request.messages,
            );
        }
    }
    Ok(request)
}

fn validate_extra_body(extra_body: &BTreeMap<String, serde_json::Value>) -> Result<(), LlmError> {
    const RESERVED: &[&str] = &[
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
    ];
    if let Some(field) = RESERVED
        .iter()
        .find(|field| extra_body.contains_key(**field))
    {
        return Err(LlmError::ExtraBodyCollision((*field).to_owned()));
    }
    Ok(())
}

#[cfg(test)]
fn build_request(
    provider: &AttemptConfig,
    model: &AttemptModel,
    prompt: &tau_proto::AgentPromptCreated,
) -> ChatRequest {
    try_build_request(provider, model, prompt).expect("test request tools must be supported")
}

fn debug_file_prefix(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
) -> serde_json::Value {
    let mut metadata = serde_json::json!({
        "session_id": prompt.session_id,
        "agent_prompt_id": prompt.agent_prompt_id,
        "transport": "http-sse",
        "backend": "chat_completions",
        "model": model.id,
        "operation": match prompt.operation {
            tau_proto::PromptOperation::Inference => "inference",
            tau_proto::PromptOperation::StandaloneCompaction => "compact",
        },
        "logical_attempt": provider_attempt.get(),
    });
    wire_dispatch_index.into().annotate(&mut metadata);
    metadata
}

fn submit_debug_json_with(
    prompt: &tau_proto::AgentPromptCreated,
    class: tau_provider::debug_capture_writer::ProviderDebugCaptureClass,
    debug_provider_requests: bool,
    metadata: impl FnOnce() -> serde_json::Value,
    submit: impl FnOnce(tau_provider::debug_capture_writer::ProviderDebugCapture),
) -> serde_json::Result<()> {
    if !debug_provider_requests {
        return Ok(());
    }
    let metadata = metadata();
    submit(
        path_tau_provider_debug_capture_writer::ProviderDebugCapture::new(
            prompt.session_id.clone(),
            prompt.agent_prompt_id.clone(),
            class,
            serde_json::to_vec_pretty(&metadata)?,
        ),
    );
    Ok(())
}

fn provider_request_debug_metadata(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    body: &ChatRequest,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
) -> serde_json::Value {
    let mut body = serde_json::to_value(body).expect("Chat request serializes");
    redact_image_data_urls(&mut body);
    let mut metadata = serde_json::json!({
        "session_id": prompt.session_id,
        "agent_prompt_id": prompt.agent_prompt_id,
        "transport": "http-sse",
        "backend": "chat_completions",
        "model": model.id,
        "context_item_count": prompt.context.flatten_iter().count(),
        "tool_count": prompt.tools.len(),
        "tool_choice": prompt.tool_choice,
        "body": body,
        "operation": match prompt.operation {
            tau_proto::PromptOperation::Inference => "inference",
            tau_proto::PromptOperation::StandaloneCompaction => "compact",
        },
        "logical_attempt": provider_attempt.get(),
    });
    wire_dispatch_index.into().annotate(&mut metadata);
    metadata
}

fn redact_image_data_urls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) if text.starts_with("data:image/") => {
            *text = "[image data omitted]".to_owned();
        }
        serde_json::Value::Array(values) => {
            for value in values {
                redact_image_data_urls(value);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values_mut() {
                redact_image_data_urls(value);
            }
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

fn maybe_debug_submit_provider_request(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    debug_provider_requests: bool,
    body: &ChatRequest,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
) {
    maybe_debug_submit_provider_request_with(
        prompt,
        model,
        debug_provider_requests,
        body,
        provider_attempt,
        wire_dispatch_index,
        submit_provider_capture,
    );
}

fn maybe_debug_submit_provider_request_with(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    debug_provider_requests: bool,
    body: &ChatRequest,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
    submit: impl FnOnce(tau_provider::debug_capture_writer::ProviderDebugCapture),
) {
    if let Err(error) = submit_debug_json_with(
        prompt,
        path_tau_provider_debug_capture_writer::ProviderDebugCaptureClass::HttpSseRequest,
        debug_provider_requests,
        || {
            provider_request_debug_metadata(
                prompt,
                model,
                body,
                provider_attempt,
                wire_dispatch_index,
            )
        },
        submit,
    ) {
        tracing::warn!(
            target: LOG_TARGET,
            session_id = %prompt.session_id,
            agent_prompt_id = %prompt.agent_prompt_id,
            "failed to serialize chat completions provider request debug capture: {error}",
        );
    }
}

fn maybe_debug_submit_provider_response(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    debug_provider_requests: bool,
    state: &StreamState,
    raw_events: &[serde_json::Value],
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
) {
    maybe_debug_submit_provider_response_with(
        prompt,
        model,
        debug_provider_requests,
        state,
        raw_events,
        provider_attempt,
        wire_dispatch_index,
        submit_provider_capture,
    );
}

/// Submit an eligible successful-response capture while making raw-bound
/// ineligibility bypass the complete metadata and sink path.
fn maybe_debug_submit_captured_provider_response(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    debug_provider_requests: bool,
    state: &StreamState,
    raw_events: &DebugEventCapture,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
) {
    let Some(raw_events) = raw_events.eligible_events() else {
        return;
    };
    maybe_debug_submit_provider_response(
        prompt,
        model,
        debug_provider_requests,
        state,
        raw_events,
        provider_attempt,
        wire_dispatch_index,
    );
}

#[allow(clippy::too_many_arguments)] // Capture payload and injectable sink have distinct test ownership.
fn maybe_debug_submit_provider_response_with(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    debug_provider_requests: bool,
    state: &StreamState,
    raw_events: &[serde_json::Value],
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
    submit: impl FnOnce(tau_provider::debug_capture_writer::ProviderDebugCapture),
) {
    if let Err(error) = submit_debug_json_with(
        prompt,
        path_tau_provider_debug_capture_writer::ProviderDebugCaptureClass::HttpSseResponse,
        debug_provider_requests,
        || {
            provider_response_debug_metadata(
                prompt,
                model,
                state,
                raw_events,
                provider_attempt,
                wire_dispatch_index,
            )
        },
        submit,
    ) {
        tracing::warn!(
            target: LOG_TARGET,
            session_id = %prompt.session_id,
            agent_prompt_id = %prompt.agent_prompt_id,
            "failed to serialize chat completions provider response debug capture: {error}",
        );
    }
}

fn provider_response_debug_metadata(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    state: &StreamState,
    raw_events: &[serde_json::Value],
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
) -> serde_json::Value {
    let mut metadata = debug_file_prefix(prompt, model, provider_attempt, wire_dispatch_index);
    if let serde_json::Value::Object(map) = &mut metadata {
        map.insert(
            "usage".to_owned(),
            serde_json::to_value(state.usage()).unwrap_or_default(),
        );
        map.insert(
            "stop_reason".to_owned(),
            serde_json::to_value(state.stop_reason()).unwrap_or_default(),
        );
        map.insert(
            "output_items".to_owned(),
            serde_json::to_value(state.output_items()).unwrap_or_default(),
        );
        map.insert(
            "raw_events".to_owned(),
            serde_json::Value::Array(raw_events.to_vec()),
        );
    }
    metadata
}

fn maybe_debug_submit_provider_http_error(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    debug_provider_requests: bool,
    status: u16,
    body: &str,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
) {
    maybe_debug_submit_provider_http_error_with(
        prompt,
        model,
        debug_provider_requests,
        status,
        body,
        provider_attempt,
        wire_dispatch_index,
        submit_provider_capture,
    );
}

/// Finalize the one failure-side provider capture for an attempt.
fn finalize_provider_capture(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    debug_provider_requests: bool,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: Option<CaptureCorrelation>,
    error: &LlmError,
) {
    let Some(wire_dispatch_index) = wire_dispatch_index else {
        return;
    };
    match error {
        LlmError::HttpStatus(status, body) | LlmError::HttpStatusHinted(status, body, _) => {
            maybe_debug_submit_provider_http_error(
                prompt,
                model,
                debug_provider_requests,
                *status,
                body,
                provider_attempt,
                wire_dispatch_index,
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)] // Capture payload and injectable sink have distinct test ownership.
fn maybe_debug_submit_provider_http_error_with(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    debug_provider_requests: bool,
    status: u16,
    body: &str,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
    submit: impl FnOnce(tau_provider::debug_capture_writer::ProviderDebugCapture),
) {
    if let Err(error) = submit_debug_json_with(
        prompt,
        path_tau_provider_debug_capture_writer::ProviderDebugCaptureClass::HttpSseResponse,
        debug_provider_requests,
        || {
            provider_http_error_debug_metadata(
                prompt,
                model,
                status,
                body,
                provider_attempt,
                wire_dispatch_index,
            )
        },
        submit,
    ) {
        tracing::warn!(
            target: LOG_TARGET,
            session_id = %prompt.session_id,
            agent_prompt_id = %prompt.agent_prompt_id,
            "failed to serialize chat completions provider HTTP-error debug capture: {error}",
        );
    }
}

fn provider_http_error_debug_metadata(
    prompt: &tau_proto::AgentPromptCreated,
    model: &AttemptModel,
    status: u16,
    body: &str,
    provider_attempt: tau_proto::ProviderAttempt,
    wire_dispatch_index: impl Into<CaptureCorrelation> + Copy,
) -> serde_json::Value {
    let mut metadata = debug_file_prefix(prompt, model, provider_attempt, wire_dispatch_index);
    if let serde_json::Value::Object(map) = &mut metadata {
        map.insert("http_status".to_owned(), serde_json::json!(status));
        map.insert("body".to_owned(), serde_json::json!(body));
    }
    metadata
}

fn reasoning_text_context_item(reasoning: &str) -> Option<ContextItem> {
    (!reasoning.is_empty()).then(|| {
        ContextItem::ReasoningText(ReasoningTextItem {
            kind: ReasoningTextKind::Full,
            text: reasoning.to_owned(),
        })
    })
}

fn output_token_cap_fields(completion: bool, max_output_tokens: u32) -> (Option<u32>, Option<u32>) {
    if max_output_tokens == 0 {
        return (None, None);
    }
    if completion {
        (None, Some(max_output_tokens))
    } else {
        (Some(max_output_tokens), None)
    }
}

fn append_context_block(
    block: &tau_proto::ContextBlock,
    reasoning_replay: ReasoningReplay,
    image_budget: &mut ImageRequestBudget,
    messages: &mut Vec<serde_json::Value>,
) {
    match block {
        tau_proto::ContextBlock::UserInput(block) => {
            for item in &block.items {
                let message = match item {
                    ContextItem::Message(message) => message.clone(),
                    _ => continue,
                };
                let text = message_text(&message);
                if text.is_empty() || message.role == ContextRole::User && text.trim().is_empty() {
                    continue;
                }
                let content = if message.role == ContextRole::ToolData {
                    tool_output_content(
                        text,
                        &message.provider_content,
                        image_budget,
                        messages.len(),
                    )
                } else {
                    serde_json::Value::String(text)
                };
                messages.push(serde_json::json!({
                    "role": role_wire(&message.role),
                    "content": content,
                }));
            }
        }
        tau_proto::ContextBlock::AssistantResponse(block) => {
            let mut reasoning = String::new();
            let mut text = String::new();
            let mut tool_calls = Vec::new();
            for item in &block.output_items {
                match item {
                    ContextItem::ReasoningText(item) if item.kind == ReasoningTextKind::Full => {
                        reasoning.push_str(&item.text);
                    }
                    ContextItem::ReasoningText(_) => {}
                    ContextItem::Reasoning(item) => {
                        if let Some(part) = chat_completions_reasoning_text(item) {
                            reasoning.push_str(&part);
                        }
                    }
                    ContextItem::Message(message) if message.role == ContextRole::Assistant => {
                        text.push_str(&message_text(message));
                    }
                    ContextItem::ToolCall(call) => {
                        tool_calls.push(serde_json::json!({
                            "id": call.call_id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": function_call_arguments_json(call),
                            }
                        }));
                    }
                    ContextItem::Message(_)
                    | ContextItem::ToolResult(_)
                    | ContextItem::LocalCompactionNarrative(_)
                    | ContextItem::CompactionTrigger
                    | ContextItem::Compaction(_)
                    | ContextItem::UnknownProviderItem(_) => {}
                }
            }
            if text.is_empty() && reasoning.is_empty() && tool_calls.is_empty() {
                return;
            }
            #[derive(Serialize)]
            struct AssistantReplayMessage {
                role: &'static str,
                content: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                reasoning_content: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                reasoning: Option<String>,
                #[serde(skip_serializing_if = "Vec::is_empty")]
                tool_calls: Vec<serde_json::Value>,
            }

            let reasoning = (!reasoning.is_empty()).then_some(reasoning);
            let reasoning_content = match reasoning_replay {
                ReasoningReplay::ReasoningContent | ReasoningReplay::Both => reasoning.clone(),
                ReasoningReplay::Reasoning => None,
            };
            let reasoning = match reasoning_replay {
                ReasoningReplay::Reasoning | ReasoningReplay::Both => reasoning,
                ReasoningReplay::ReasoningContent => None,
            };
            messages.push(
                serde_json::to_value(AssistantReplayMessage {
                    role: "assistant",
                    content: (!text.is_empty()).then_some(text),
                    reasoning_content,
                    reasoning,
                    tool_calls,
                })
                .expect("assistant replay message serializes"),
            );
        }
        tau_proto::ContextBlock::ToolResults(block) => {
            for result in &block.items {
                let content = tool_output_content(
                    result.render_provider_text(),
                    &result.provider_content,
                    image_budget,
                    messages.len(),
                );
                messages.push(serde_json::json!({
                    "role": "tool",
                    "tool_call_id": result.call_id,
                    "content": content,
                }));
            }
        }
    }
}

/// Preserve the chronological carrier while sharing the request image budget.
fn tool_output_content(
    text: String,
    parts: &[tau_proto::ToolResultContentPart],
    image_budget: &mut ImageRequestBudget,
    message_index: usize,
) -> serde_json::Value {
    if parts.is_empty() {
        return serde_json::Value::String(text);
    }
    if !image_budget.supports_image_tool_results {
        return serde_json::Value::String(format!(
            "{text}\n[image omitted: this Chat Completions route does not support native image tool output]"
        ));
    }

    let mut content = vec![serde_json::json!({"type": "text", "text": text})];
    for (index, part) in parts.iter().enumerate() {
        let Some(image) = part.inline_image() else {
            content.push(serde_json::json!({"type":"text","text":"[audio omitted: unsupported provider route]"}));
            continue;
        };
        if image.data.is_empty() {
            content.push(serde_json::json!({"type":"text","text":format!("[image {} unavailable: prepared blob not found]", index + 1)}));
            continue;
        }
        if let Some(route) = &mut image_budget.route {
            content.push(route.placeholder(message_index, content.len(), image));
            continue;
        }
        if !image_budget.reserve(image) {
            content.push(serde_json::json!({
                "type": "text",
                "text": "[image omitted: aggregate provider image request limit exceeded]",
            }));
            continue;
        }
        content.push(image_part(image));
    }
    serde_json::Value::Array(content)
}

fn data_url_len(image: &tau_proto::ImageContent) -> usize {
    "data:;base64,".len() + image.media_type.mime_type().len() + image.data.len().div_ceil(3) * 4
}

fn image_part(image: &tau_proto::ImageContent) -> serde_json::Value {
    image_url_part(format!(
        "data:{};base64,{}",
        image.media_type.mime_type(),
        BASE64_STANDARD.encode(&image.data)
    ))
}

fn image_url_part(url: String) -> serde_json::Value {
    serde_json::json!({"type":"image_url","image_url":{"url":url,"detail":"high"}})
}

#[cfg(test)]
fn tool_result_text(status: ToolResultStatus, output: &tau_proto::ToolResponse) -> String {
    tau_proto::ToolResultItem {
        call_id: String::new().into(),
        tool_type: ToolType::Function,
        status,
        output: output.clone(),
        presentation: Default::default(),
        provider_content: Vec::new(),
    }
    .render_provider_text()
}

fn function_call_arguments_json(call: &ToolCallItem) -> String {
    call.raw_arguments_json.clone().unwrap_or_else(|| {
        serde_json::to_string(&cbor_to_json(&call.arguments)).unwrap_or_default()
    })
}

fn chat_completions_reasoning_text(item: &OpaqueProviderItem) -> Option<String> {
    let value = cbor_to_json(item.value());
    if value.get("type").and_then(|value| value.as_str()) != Some("chat_completions_reasoning") {
        return None;
    }
    value
        .get("reasoning_content")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn message_text(message: &tau_proto::MessageItem) -> String {
    let mut text = String::new();
    for part in &message.content {
        match part {
            ContentPart::Text { text: part }
            | ContentPart::SyntheticCompactionSummary { text: part }
            | ContentPart::HarnessInternalText { text: part, .. } => {
                text.push_str(part);
            }
            ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid => {}
        }
    }
    text
}

fn role_wire(role: &ContextRole) -> &'static str {
    match role {
        ContextRole::System => "system",
        ContextRole::Developer => "system",
        ContextRole::User | ContextRole::ToolData => "user",
        ContextRole::Assistant => "assistant",
    }
}

/// Consume the private schema annotation even when tools are retained only
/// for prefix reuse. Never select a grammar from descriptions or past calls.
fn scheme_exec_grammar(
    provider: &AttemptConfig,
    prompt: &tau_proto::AgentPromptCreated,
    tools: &mut [serde_json::Value],
) -> Option<serde_json::Value> {
    let (spec, tool) = prompt
        .tools
        .iter()
        .zip(tools)
        .find(|(spec, _)| spec.name.as_str() == "exec")?;
    let code = tool
        .pointer_mut("/function/parameters/properties/code")?
        .as_object_mut()?;
    if code.remove(tau_proto::SCHEME_EXEC_MARKER)?.as_bool() != Some(true)
        || !provider.compat.scheme_exec_grammar
        || prompt.tool_choice != ToolChoice::Auto
    {
        return None;
    }
    Some(serde_json::json!([{
        "name": spec.model_visible_name.as_ref().unwrap_or(&spec.name),
        "parameter": "code",
        "syntax": "lark",
        "definition": include_str!("scheme.lark"),
    }]))
}

fn convert_tool_definition(tool: &ToolDefinition) -> Result<serde_json::Value, LlmError> {
    if tool.tool_type != ToolType::Function {
        return Err(LlmError::UnsupportedToolType(tool.tool_type));
    }
    Ok(serde_json::json!({
        "type": "function",
        "function": {
            "name": tool.model_visible_name.as_ref().unwrap_or(&tool.name),
            "description": tool.description,
            "parameters": tool.parameters,
        }
    }))
}

fn apply_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<(), LlmError> {
    state.unknown.fields(
        "chat_completions.event",
        event,
        &[
            "choices",
            "created",
            "error",
            "id",
            "model",
            "object",
            "obfuscation",
            "provider",
            "service_tier",
            "system_fingerprint",
            "usage",
        ],
    );
    if let Some(choices) = event["choices"].as_array() {
        for choice in choices {
            state.unknown.fields(
                "chat_completions.choice",
                choice,
                &["delta", "finish_reason", "index"],
            );
            state.unknown.fields(
                "chat_completions.delta",
                &choice["delta"],
                &[
                    "content",
                    "reasoning",
                    "reasoning_content",
                    "role",
                    "thinking",
                    "tool_calls",
                    "function_call",
                    "refusal",
                ],
            );
        }
    }
    // Observe compact shape separately, but still run the ordinary parser and
    // callbacks. The extension's transient sampling seam is intentionally
    // unchanged until its separately approved boundary change.
    let compact_validation = state
        .compact_validator
        .as_mut()
        .map_or(Ok(()), |validator| validator.observe(event));
    let parsed = (|| {
        if let Some(id) = event.get("id") {
            state.accounting.borrow_mut().provider_response_id = id.as_str().map(ToOwned::to_owned);
        }
        if let Some(usage) = event.get("usage") {
            capture_usage(state, usage);
        }
        apply_stream_error(event)?;
        let Some(choice) = first_stream_choice(event) else {
            return Ok(());
        };
        let delta = &choice["delta"];
        if state.observed_finish_reason.is_some() && has_output_delta(delta) {
            return Err(LlmError::InvalidStream("provider sent output after finish"));
        }
        if let Err(error) = apply_text_delta(state, delta) {
            if state.semantic_progress == SemanticProgress::Parsed {
                on_update(state);
            }
            return Err(error);
        }
        // Preserve the semantic fact before a later parser for the same event
        // can fail (for example, repetitive tool arguments after
        // accepted content).
        if state.semantic_progress == SemanticProgress::Parsed {
            on_update(state);
        }
        if let Err(error) = apply_tool_call_deltas(state, delta) {
            if state.semantic_progress == SemanticProgress::Parsed {
                on_update(state);
            }
            return Err(error);
        }
        apply_finish_reason(state, choice)?;
        if state.semantic_progress == SemanticProgress::Parsed {
            on_update(state);
        }
        Ok(())
    })();
    compact_validation.and(parsed)
}

fn apply_stream_error(event: &serde_json::Value) -> Result<(), LlmError> {
    let Some(error) = event.get("error") else {
        return Ok(());
    };
    if error.is_null() {
        return Ok(());
    }
    let Some(error) = error.as_object() else {
        return Err(LlmError::StreamError(stream_retry(RetryClass::Unknown)));
    };
    Err(LlmError::StreamError(classify_stream_error(error)))
}

fn classify_stream_error(error: &serde_json::Map<String, serde_json::Value>) -> StreamFailure {
    let classification = CanonicalIdentifierFamily::from_stream_error(error)
        .classified()
        .and_then(classify_structured_identifier)
        .unwrap_or_else(|| {
            error
                .get("code")
                .and_then(serde_json::Value::as_u64)
                .and_then(|status| u16::try_from(status).ok())
                .map_or(
                    ErrorClassification::Retry(RetryClass::Unknown),
                    ErrorClassification::from_numeric_status,
                )
        });
    match classification {
        ErrorClassification::Terminal(failure_kind) => StreamFailure {
            live_detail: None,
            retry: None,
            failure_kind: Some(failure_kind),
        },
        ErrorClassification::Retry(class) => StreamFailure {
            live_detail: RetryDetail::from_error(error),
            ..stream_retry(class)
        },
    }
}

fn stream_retry(class: RetryClass) -> StreamFailure {
    StreamFailure {
        live_detail: None,
        retry: Some(RetryDecision::new(class)),
        failure_kind: None,
    }
}

fn first_stream_choice(event: &serde_json::Value) -> Option<&serde_json::Value> {
    event["choices"]
        .as_array()
        .and_then(|choices| choices.first())
}

const REASONING_ALIASES: [&str; 3] = ["reasoning_content", "reasoning", "thinking"];

fn has_output_delta(delta: &serde_json::Value) -> bool {
    non_empty_str(&delta["content"]).is_some()
        || REASONING_ALIASES
            .iter()
            .any(|key| non_empty_str(&delta[*key]).is_some())
        || delta["tool_calls"]
            .as_array()
            .is_some_and(|calls| !calls.is_empty())
}

fn apply_text_delta(state: &mut StreamState, delta: &serde_json::Value) -> Result<bool, LlmError> {
    let mut changed = false;
    let mut reasoning_aliases = [""; REASONING_ALIASES.len()];
    let mut reasoning_alias_count = 0;
    for key in REASONING_ALIASES {
        if let Some(reasoning) = non_empty_str(&delta[key]) {
            if reasoning_aliases[..reasoning_alias_count].contains(&reasoning) {
                continue;
            }
            reasoning_aliases[reasoning_alias_count] = reasoning;
            reasoning_alias_count += 1;
            state.append_reasoning_delta(reasoning)?;
            changed = true;
        }
    }
    if let Some(content) = non_empty_str(&delta["content"]) {
        changed |= append_content_delta(state, content)?;
    }
    Ok(changed)
}

fn apply_tool_call_deltas(
    state: &mut StreamState,
    delta: &serde_json::Value,
) -> Result<(), LlmError> {
    if let Some(tool_calls) = delta["tool_calls"].as_array() {
        for tool_call in tool_calls {
            apply_tool_call_delta(state, tool_call)?;
        }
    }
    Ok(())
}

fn apply_tool_call_delta(
    state: &mut StreamState,
    tool_call: &serde_json::Value,
) -> Result<(), LlmError> {
    let index = match tool_call.get("index") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .ok_or(LlmError::InvalidStream("invalid tool call index"))?,
        ),
    };
    let function = &tool_call["function"];
    let id = non_empty_str(&tool_call["id"]);
    let name = non_empty_str(&function["name"]);
    let arguments = non_empty_str(&function["arguments"]);
    if id.is_none() && name.is_none() && arguments.is_none() {
        return Ok(());
    }

    let implicit = index.is_none();
    let index = index.unwrap_or(0);
    if (implicit && state.tool_call_output_indices.keys().any(|&slot| slot != 0))
        || (index != 0 && state.used_implicit_tool_call_index)
    {
        return Err(LlmError::InvalidStream("ambiguous tool call index"));
    }

    update_tool_call_metadata(state, index, id, name)?;
    state.used_implicit_tool_call_index |= implicit;
    if let Some(arguments) = arguments {
        state.append_tool_arguments_delta(index, arguments)?;
    }
    Ok(())
}

fn update_tool_call_metadata(
    state: &mut StreamState,
    index: usize,
    id: Option<&str>,
    name: Option<&str>,
) -> Result<(), LlmError> {
    // Check both identity fields before committing either or accepting
    // arguments.
    let entry = state.tool_call_at_mut(index);
    if id.is_some_and(|id| !entry.id.is_empty() && entry.id != id)
        || name.is_some_and(|name| !entry.name.is_empty() && entry.name != name)
    {
        return Err(LlmError::InvalidStream("conflicting tool call identity"));
    }
    if let Some(id) = id
        && entry.id.is_empty()
    {
        id.clone_into(&mut entry.id);
    }
    if let Some(name) = name
        && entry.name.is_empty()
    {
        name.clone_into(&mut entry.name);
        state.semantic_progress = SemanticProgress::Parsed;
        state.record_deadline_semantic_progress();
    }
    Ok(())
}

fn non_empty_str(value: &serde_json::Value) -> Option<&str> {
    value.as_str().filter(|value| !value.is_empty())
}

fn apply_finish_reason(
    state: &mut StreamState,
    choice: &serde_json::Value,
) -> Result<(), LlmError> {
    let next = match choice.get("finish_reason") {
        None | Some(serde_json::Value::Null) => return Ok(()),
        Some(value) => match value.as_str() {
            Some("tool_calls") => ProviderStopReason::ToolCalls,
            Some("stop") => ProviderStopReason::EndTurn,
            Some("length") => ProviderStopReason::Length,
            other => {
                state
                    .unknown
                    .observe("chat_completions.finish_reason", other);
                return Err(LlmError::UnknownFinishReason);
            }
        },
    };
    if state
        .observed_finish_reason
        .is_some_and(|previous| previous != next)
    {
        return Err(LlmError::InvalidStream(
            "conflicting provider finish reasons",
        ));
    }
    state.observed_finish_reason = Some(next);
    Ok(())
}

fn append_content_delta(state: &mut StreamState, content: &str) -> Result<bool, LlmError> {
    state.pending_content.push_str(content);
    let mut changed = false;
    loop {
        if state.pending_content.is_empty() {
            return Ok(changed);
        }
        if state.in_think_tag {
            if let Some(index) = state.pending_content.find("</think>") {
                let reasoning = state.pending_content[..index].to_owned();
                state.append_reasoning_delta(&reasoning)?;
                state.pending_content.drain(..index + "</think>".len());
                state.in_think_tag = false;
                changed = true;
                continue;
            }
            let keep = partial_tag_suffix_len(&state.pending_content, "</think>");
            let emit_len = state.pending_content.len() - keep;
            if emit_len == 0 {
                return Ok(changed);
            }
            let reasoning = state.pending_content[..emit_len].to_owned();
            state.append_reasoning_delta(&reasoning)?;
            state.pending_content.drain(..emit_len);
            return Ok(true);
        }

        if let Some(index) = state.pending_content.find("<think>") {
            let text = state.pending_content[..index].to_owned();
            state.append_assistant_text_delta(&text)?;
            state.pending_content.drain(..index + "<think>".len());
            state.in_think_tag = true;
            changed = true;
            continue;
        }
        let keep = partial_tag_suffix_len(&state.pending_content, "<think>");
        let emit_len = state.pending_content.len() - keep;
        if emit_len == 0 {
            return Ok(changed);
        }
        let text = state.pending_content[..emit_len].to_owned();
        state.append_assistant_text_delta(&text)?;
        state.pending_content.drain(..emit_len);
        return Ok(true);
    }
}

fn partial_tag_suffix_len(text: &str, tag: &str) -> usize {
    let mut keep = 0;
    for len in 1..tag.len() {
        if text.ends_with(&tag[..len]) {
            keep = len;
        }
    }
    keep
}

fn flush_pending_content(
    state: &mut StreamState,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<(), LlmError> {
    if state.pending_content.is_empty() {
        return Ok(());
    }
    if state.in_think_tag {
        let reasoning = state.pending_content.clone();
        state.append_reasoning_delta(&reasoning)?;
    } else {
        let text = state.pending_content.clone();
        state.append_assistant_text_delta(&text)?;
    }
    state.pending_content.clear();
    on_update(state);
    Ok(())
}

fn capture_usage(state: &mut StreamState, usage: &serde_json::Value) {
    if let Some(cache) = &state.cache {
        cache.record_usage(usage, state.cache_usage);
    }
    state.input_tokens = usage["prompt_tokens"].as_u64();
    state.output_tokens = usage["completion_tokens"].as_u64();
    match state.cache_usage {
        CacheUsageCompat::None => {}
        CacheUsageCompat::OpenAi => {
            state.cached_tokens = usage["prompt_tokens_details"]["cached_tokens"].as_u64();
            state.cache_write_tokens = usage["prompt_tokens_details"]["cache_write_tokens"]
                .as_u64()
                .or_else(|| usage["cache_write_tokens"].as_u64());
        }
        CacheUsageCompat::DeepSeek => {
            state.cached_tokens = usage["prompt_cache_hit_tokens"].as_u64();
            state.cache_miss_tokens = usage["prompt_cache_miss_tokens"].as_u64();
        }
    }
    state.accounting.borrow_mut().usage = state.usage();
}

/// Normalize potentially contradictory provider cache counters against total
/// input.
fn normalize_cache_usage(
    capability: CacheUsageCompat,
    input: u64,
    reads: Option<u64>,
    writes: Option<u64>,
    misses: Option<u64>,
) -> Option<Box<tau_proto::ProviderCacheUsage>> {
    if capability == CacheUsageCompat::None
        || (reads.is_none() && writes.is_none() && misses.is_none())
    {
        return None;
    }
    Some(Box::new(
        tau_proto::ProviderCacheUsage {
            read_tokens: reads,
            write_tokens: writes,
            miss_tokens: misses,
            cacheable_prefix_tokens: None,
            refresh_reason: Some(tau_proto::ProviderCacheRefreshReason::OrdinaryRequest),
            expiry_confidence: Some(match capability {
                CacheUsageCompat::DeepSeek => {
                    tau_proto::ProviderCacheExpiryConfidence::Probabilistic
                }
                CacheUsageCompat::OpenAi | CacheUsageCompat::None => {
                    tau_proto::ProviderCacheExpiryConfidence::Unknown
                }
            }),
            avoided_prefill_tokens: reads,
            storage_token_micros: None,
        }
        .normalized(input),
    ))
}

fn bounded_provider_error(text: &str) -> String {
    const MAX_CHARS: usize = 512;
    let mut out = text.chars().take(MAX_CHARS).collect::<String>();
    if text.chars().nth(MAX_CHARS).is_some() {
        out.push('…');
    }
    out
}

fn assistant_text_item(text: impl Into<String>) -> ContextItem {
    ContextItem::Message(tau_proto::MessageItem {
        provider_content: Vec::new(),
        role: ContextRole::Assistant,
        content: vec![ContentPart::Text { text: text.into() }],
        phase: None,
        responses_raw_json: None,
    })
}

fn effort_wire(
    effort: tau_proto::NativeReasoningEffort,
    wire: ReasoningEffortWire,
) -> &'static str {
    match (effort, wire) {
        (tau_proto::NativeReasoningEffort::XHigh, ReasoningEffortWire::Literal) => "xhigh",
        (tau_proto::NativeReasoningEffort::Max, ReasoningEffortWire::Literal) => "max",
        (effort, _) => match effort {
            tau_proto::NativeReasoningEffort::None => "none",
            tau_proto::NativeReasoningEffort::Minimal => "minimal",
            tau_proto::NativeReasoningEffort::Low => "low",
            tau_proto::NativeReasoningEffort::Medium => "medium",
            tau_proto::NativeReasoningEffort::High => "high",
            tau_proto::NativeReasoningEffort::XHigh | tau_proto::NativeReasoningEffort::Max => {
                "high"
            }
        },
    }
}

fn cbor_to_json(value: &tau_proto::CborValue) -> serde_json::Value {
    match value {
        tau_proto::CborValue::Null => serde_json::Value::Null,
        tau_proto::CborValue::Bool(v) => serde_json::Value::Bool(*v),
        tau_proto::CborValue::Integer(v) => {
            let n: i128 = (*v).into();
            serde_json::json!(n)
        }
        tau_proto::CborValue::Float(v) => serde_json::Number::from_f64(*v)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        tau_proto::CborValue::Text(v) => serde_json::Value::String(v.clone()),
        tau_proto::CborValue::Bytes(bytes) => serde_json::Value::Array(
            bytes
                .iter()
                .map(|byte| serde_json::Value::Number((*byte).into()))
                .collect(),
        ),
        tau_proto::CborValue::Array(items) => {
            serde_json::Value::Array(items.iter().map(cbor_to_json).collect())
        }
        tau_proto::CborValue::Map(entries) => {
            let mut map = serde_json::Map::new();
            for (key, value) in entries {
                let key = match key {
                    tau_proto::CborValue::Text(text) => text.clone(),
                    other => serde_json::to_string(&cbor_to_json(other)).unwrap_or_default(),
                };
                map.insert(key, cbor_to_json(value));
            }
            serde_json::Value::Object(map)
        }
        tau_proto::CborValue::Tag(_, inner) => cbor_to_json(inner),
        _ => serde_json::Value::Null,
    }
}

fn json_to_cbor(value: &serde_json::Value) -> tau_proto::CborValue {
    match value {
        serde_json::Value::Null => tau_proto::CborValue::Null,
        serde_json::Value::Bool(v) => tau_proto::CborValue::Bool(*v),
        serde_json::Value::Number(v) => {
            if let Some(n) = v.as_i64() {
                tau_proto::CborValue::Integer(n.into())
            } else if let Some(n) = v.as_u64() {
                tau_proto::CborValue::Integer(n.into())
            } else if let Some(n) = v.as_f64() {
                tau_proto::CborValue::Float(n)
            } else {
                tau_proto::CborValue::Null
            }
        }
        serde_json::Value::String(v) => tau_proto::CborValue::Text(v.clone()),
        serde_json::Value::Array(items) => {
            tau_proto::CborValue::Array(items.iter().map(json_to_cbor).collect())
        }
        serde_json::Value::Object(map) => tau_proto::CborValue::Map(
            map.iter()
                .map(|(key, value)| (tau_proto::CborValue::Text(key.clone()), json_to_cbor(value)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests;
