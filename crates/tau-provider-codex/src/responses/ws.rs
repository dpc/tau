//! Persistent-WebSocket transport for the Codex Responses API.
//!
//! The provider owns a small pool of these connections, keyed by the
//! upstream thread UUID derived from the prompt-cache key, so the
//! connection-local `previous_response_id` cache stays warm across turns of
//! the same conversation. The pool itself lives in [`super::pool`]; this
//! module handles a single connection's lifecycle and one-turn
//! streaming.
//!
//! Wire shape:
//! - Upgrade `wss://{base_url}/codex/responses` with `Authorization`,
//!   `chatgpt-account-id`, `session-id`, `thread-id`, and the dated
//!   `OpenAI-Beta: responses_websockets=2026-02-06` header.
//! - Send one client text frame per turn: a `{ "type": "response.create", ...
//!   }` envelope produced by `super::build_ws_envelope`.
//! - Read server text frames as one decoded `response.*` event each and hand
//!   them to [`super::apply_event`].
//! - On `response.completed`/`response.done` the connection stays open and idle
//!   for the next turn.
//!
//! Threading model: each connection has two tokio tasks behind the
//! scenes — a reader looping on `stream.next()` and a writer
//! draining an outbound channel + driving a periodic client-side
//! WebSocket control ping. The control pings keep the upstream's keepalive
//! timer happy (default 25 s; the live Codex server reaps with a 1011
//! "keepalive ping timeout" close when no client pong has been seen
//! recently). They are transport control frames, not Responses requests, so
//! they cannot run inference or refresh a prompt cache. The sync [`WsConn`]
//! type holds the channel handles — `run_turn` is sync, owned by the provider's
//! main loop, and just marshals envelopes to the writer task and pulls events
//! back from the reader.

mod envelope_diagnostics;
mod reasoning_item_run;
mod request_difference;

use std::future::Future;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{io as path_std_io, thread, time as path_std_time};

use envelope_diagnostics::{EnvelopeDiagnostics, Outcome};
use futures_util::Sink as FuturesSink;
use futures_util::sink::SinkExt;
use futures_util::stream::{SplitSink, SplitStream, StreamExt};
use reasoning_item_run::ReasoningItemRun;
pub use request_difference::configure_request_difference_capture;
use request_difference::{RequestDifference, RequestIdentity};
use tau_provider::debug_capture_writer::{ProviderDebugCapture, submit_provider_debug_capture};
use tau_provider::private_attempt_trace as private_trace;
use tokio::sync::Notify;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{self, Receiver, Sender, UnboundedReceiver, UnboundedSender};
use tokio::task::AbortHandle;
use tokio::time as path_tokio_time;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_tungstenite::{WebSocketStream, tungstenite};
use tungstenite::{
    error as path_tungstenite_error, handshake as path_tungstenite_handshake,
    http as path_tungstenite_http, protocol as path_tungstenite_protocol,
};

use super::compact_stream::CompactStreamShape;
use super::response_capture::ResponseCapture;
use super::{
    CachedResponseAnchor, DEFAULT_PROVIDER_STREAM_IDLE_TIMEOUT, ParsedEventApplication,
    ParsedEventDisposition, ProviderRawEventStream, ResponsesConfig, apply_parsed_json_event,
    apply_parsed_json_event_observed, build_ws_envelope, load_provider_stream_cassette_candidates,
    projected_retained_state_bytes, record_provider_raw_event_after, stream_idle_timeout_error,
};
use crate::cache_diagnostic::warm::WarmObservation;
use crate::common::{LlmError, PromptPayload, StreamState};
use crate::decoded_event::DecodedEvent;
use crate::responses::ws_runtime;
use crate::{TurnAbort, attempt_failure as path_crate_attempt_failure};

/// Parser language selected for one Responses envelope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResponseMode {
    /// Ordinary inference compatibility parsing.
    Ordinary,
    /// Native standalone-compaction original-event validation.
    Compact,
    /// Ordinary wire lowering with private local-summary output and no repair.
    LocalSummary,
}

/// Beta-feature header value the OpenAI WebSocket endpoint expects.
/// Dated by the server; will need a bump when OpenAI rolls a new
/// release. Pinned here as a single `const` so that bump is a
/// one-line change.
pub const OPENAI_BETA_WS: &str = "responses_websockets=2026-02-06";

/// How often the writer task sends an unsolicited WebSocket control `Ping`.
///
/// The live Codex server reaps idle connections with a 1011
/// "keepalive ping timeout" close when its own ping cycle goes
/// pong-less. The empirical window between turn N completing and a
/// reap-triggered drop on turn N+1 is ~90 s (one ping interval plus
/// two missed-pong slots). 25 s keeps us comfortably inside that
/// budget *and* under common LB / NAT idle timeouts (60 s default
/// on AWS ALB, nginx, etc.) which would otherwise hang up the TCP
/// connection mid-idle.
///
/// Doubles as a flush trigger: `tungstenite` queues an outgoing
/// `Pong` whenever the reader half processes a server `Ping`, but
/// the queued bytes only leave the wire on the next sink write.
/// Periodic WebSocket control pings ensure pongs don't sit buffered for a full
/// turn boundary.
///
/// This is transport-only: it sends no Responses envelope, performs no
/// inference, and cannot refresh a prompt cache.
const WEBSOCKET_CONTROL_PING_INTERVAL: Duration = Duration::from_secs(25);

/// Default silence limit for prewarm and standalone compaction application
/// messages. Ordinary inference selects its configured limit separately.
/// How long one WS turn may go without any application message before Tau
/// treats the socket as wedged and returns a retryable WebSocket error to the
/// caller.
const TURN_EVENT_TIMEOUT: Duration = DEFAULT_PROVIDER_STREAM_IDLE_TIMEOUT;
/// Maximum accepted WebSocket frame and complete message size.
const MAX_WS_EVENT_BYTES: usize = 1024 * 1024;
/// Maximum cumulative provider text accepted by one finite attempt.
const MAX_ATTEMPT_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum logical retained semantic state admitted by one finite attempt.
const MAX_RETAINED_STATE_BYTES: u64 = 64 * 1024 * 1024;
fn checked_attempt_response_bytes(current: u64, event: usize) -> Option<u64> {
    current
        .checked_add(u64::try_from(event).ok()?)
        .filter(|total| *total <= MAX_ATTEMPT_RESPONSE_BYTES)
}

fn malformed_text_error(response_bytes: usize) -> LlmError {
    let frame = path_crate_attempt_failure::FrameFailure::new(
        path_crate_attempt_failure::FrameFailureKind::MalformedText,
        response_bytes,
    );
    LlmError::HttpStatus(0, "stream error: websocket transport failed".to_owned()).observed(
        path_crate_attempt_failure::AttemptFailureEvidence::transport(
            path_crate_attempt_failure::TransportPhase::ResponseStream,
            true,
            path_crate_attempt_failure::TransportFailureKind::Frame(frame),
        ),
    )
}

fn writer_failure_error(kind: path_crate_attempt_failure::TransportFailureKind) -> LlmError {
    LlmError::HttpStatus(0, "stream error: websocket transport failed".to_owned()).observed(
        path_crate_attempt_failure::AttemptFailureEvidence::transport(
            path_crate_attempt_failure::TransportPhase::ResponseStream,
            true,
            kind,
        ),
    )
}
/// Absolute bound for a best-effort cache prewarm after its request is sent.
pub(super) const PREWARM_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time allowed for DNS, TCP, TLS, and the WebSocket HTTP upgrade.
///
/// Provider-frame idle time is governed separately after the upgrade succeeds.
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Provider event timing bounds for one WebSocket envelope.
struct EnvelopeTimeouts {
    /// Maximum quiet interval between consumed Text application messages.
    idle: Duration,
    /// Optional absolute bound regardless of provider frame activity.
    absolute: Option<Duration>,
}

/// Optional recording, evidence, and deadline policy for one envelope run.
struct EnvelopeExecution<'a> {
    /// Optional private byte-difference attribution for a successful send.
    request_identity: Option<RequestIdentity>,
    /// Observe attempted enqueue after the final cancellation check, including
    /// a closed writer; this does not assert acceptance or successful send.
    on_transport_dispatch: Option<&'a mut dyn FnMut(usize)>,
    /// Exact capture after the enqueue attempt, even on failure; serialization
    /// cannot move cancellation checks.
    after_transport_dispatch: Option<&'a mut dyn FnMut(&super::WsResponseCreate)>,
    /// VCR stream receiving accepted provider frames.
    recording_stream: Option<&'a mut ProviderRawEventStream>,
    /// Best-effort private received-text evidence, independent of VCR
    /// acceptance.
    response_capture: Option<&'a mut ResponseCapture>,
    /// Parser work allowed for failure evidence.
    evidence_mode: crate::attempt_failure::ProviderEvidenceMode,
    /// Idle and absolute response deadlines.
    timeouts: EnvelopeTimeouts,
    /// Response event language for this envelope.
    response_mode: ResponseMode,
}

/// Applies the WebSocket-only rate-limit side channel before delegating
/// ordinary Responses events to the transport-neutral event parser.
fn apply_ws_json_event(
    state: &mut StreamState,
    event: &serde_json::Value,
    raw_item_json: Option<&str>,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<bool, LlmError> {
    apply_ws_json_event_observed_with_limit(
        state,
        event,
        raw_item_json,
        MAX_RETAINED_STATE_BYTES,
        on_update,
    )
    .map(|application| application.terminal)
}

fn apply_ws_json_event_with_limit(
    state: &mut StreamState,
    event: &serde_json::Value,
    raw_item_json: Option<&str>,
    retained_state_limit: u64,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<bool, LlmError> {
    apply_ws_json_event_observed_with_limit(
        state,
        event,
        raw_item_json,
        retained_state_limit,
        on_update,
    )
    .map(|application| application.terminal)
}

fn apply_ws_json_event_observed_with_limit(
    state: &mut StreamState,
    event: &serde_json::Value,
    raw_item_json: Option<&str>,
    retained_state_limit: u64,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<ParsedEventApplication, LlmError> {
    if let Some(observation) = crate::quota::parse_ws_event_value(event) {
        state.quota_observation = Some(observation);
        on_update(state);
        return Ok(ParsedEventApplication {
            terminal: false,
            disposition: ParsedEventDisposition::Recognized,
        });
    }
    let retained_state_bytes = projected_retained_state_bytes(state, event, raw_item_json)?;
    if retained_state_limit < retained_state_bytes {
        return Err(LlmError::ResponseResourceLimit);
    }
    let application = apply_parsed_json_event_observed(state, event, raw_item_json, on_update)?;
    state.commit_retained_state_bytes(retained_state_bytes);
    Ok(application)
}

fn websocket_config() -> path_tungstenite_protocol::WebSocketConfig {
    path_tungstenite_protocol::WebSocketConfig::default()
        .max_frame_size(Some(MAX_WS_EVENT_BYTES))
        .max_message_size(Some(MAX_WS_EVENT_BYTES))
}

fn apply_ws_replay_decoded_event(
    state: &mut StreamState,
    decoded: &crate::decoded_event::DecodedEvent<'_>,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<bool, LlmError> {
    if let Some(observation) = crate::quota::parse_ws_event_value(decoded.value()) {
        state.quota_observation = Some(observation);
        on_update(state);
        return Ok(false);
    }
    apply_parsed_json_event(state, decoded.value(), decoded.raw_item(), on_update)
}

type SharedStream = WebSocketStream<reqwest::Upgraded>;
type Sink = SplitSink<SharedStream, Message>;
type Stream = SplitStream<SharedStream>;

/// Commands sent from sync land into a connection's writer task.
enum WsCommand {
    /// Send a text frame on the wire — used for `response.create`
    /// turn envelopes.
    SendText(String, Option<RequestIdentity>),
}

/// Events surfaced from the reader task to sync land.
///
/// The reader forwards bounded raw text. The synchronous turn owner performs
/// the sole semantic event decode and reports malformed text.
enum InboundEvent {
    /// One bounded raw upstream text event.
    Event {
        /// Complete upstream text message, not an individual WebSocket frame.
        text: Utf8Bytes,
        /// Optional observation from the active existing receive owner.
        read: Option<message_read_timing::MessageRead>,
    },
    /// Server sent a `Close` frame or the stream ended cleanly without one.
    /// Carries only the semantic termination fact used by bounded diagnostics.
    Closed {
        /// Semantic close/EOF fact.
        termination: crate::attempt_failure::WsTermination,
    },
    /// One rejected provider frame whose length drives both accounting and
    /// persistent diagnostics.
    FrameFailure(crate::attempt_failure::FrameFailure),
    /// Transport / protocol error mid-stream.
    Error {
        /// Closed locally generated failure kind.
        kind: crate::attempt_failure::TransportFailureKind,
    },
    /// Tungstenite rejected a frame or complete message at Tau's explicit cap.
    ResourceLimit,
}

mod message_read_timing;
pub(crate) mod reported_timing;

const CONTROL_ABORT: u8 = 1;
const CONTROL_WRITER_SEND_FAILURE: u8 = 2;
const CONTROL_WRITER_PING_FAILURE: u8 = 4;

/// Coalesced constant-size local control path and sync-owner wake target.
struct InboundControl {
    /// Pending local control bits.
    pending: AtomicU8,
    /// Sync turn-owner thread to wake from async transport tasks.
    waiter: Mutex<Option<thread::Thread>>,
}

impl InboundControl {
    /// Constructs an empty control path.
    fn new() -> Self {
        Self {
            pending: AtomicU8::new(0),
            waiter: Mutex::new(None),
        }
    }

    /// Registers the current synchronous turn owner.
    fn register_waiter(&self) {
        *self.waiter.lock().expect("inbound waiter lock") = Some(thread::current());
    }

    /// Wakes the turn owner after provider data becomes available.
    fn notify_data(&self) {
        self.wake();
    }

    /// Coalesces one cancellation wake.
    fn notify_abort(&self) {
        self.pending.fetch_or(CONTROL_ABORT, Ordering::Release);
        self.wake();
    }

    /// Coalesces one local writer failure.
    fn notify_writer_failure(&self, kind: path_crate_attempt_failure::TransportFailureKind) {
        let pending = match kind {
            path_crate_attempt_failure::TransportFailureKind::WebSocketControlPing => {
                CONTROL_WRITER_PING_FAILURE
            }
            _ => CONTROL_WRITER_SEND_FAILURE,
        };
        self.pending.fetch_or(pending, Ordering::Release);
        self.wake();
    }

    /// Takes pending controls with cancellation priority.
    fn take(&self) -> Option<InboundControlEvent> {
        let pending = self.pending.load(Ordering::Acquire);
        if pending & CONTROL_ABORT != 0 {
            self.pending.fetch_and(!CONTROL_ABORT, Ordering::AcqRel);
            Some(InboundControlEvent::Abort)
        } else if pending & CONTROL_WRITER_SEND_FAILURE != 0 {
            self.pending
                .fetch_and(!CONTROL_WRITER_SEND_FAILURE, Ordering::AcqRel);
            Some(InboundControlEvent::WriterFailure(
                path_crate_attempt_failure::TransportFailureKind::Send,
            ))
        } else if pending & CONTROL_WRITER_PING_FAILURE != 0 {
            self.pending
                .fetch_and(!CONTROL_WRITER_PING_FAILURE, Ordering::AcqRel);
            Some(InboundControlEvent::WriterFailure(
                path_crate_attempt_failure::TransportFailureKind::WebSocketControlPing,
            ))
        } else {
            None
        }
    }

    /// Unparks the registered turn owner without accumulating wake objects.
    fn wake(&self) {
        if let Some(waiter) = self.waiter.lock().expect("inbound waiter lock").as_ref() {
            waiter.unpark();
        }
    }
}

/// Local controls that preempt queued provider data.
enum InboundControlEvent {
    /// Harness cancellation changed state.
    Abort,
    /// The socket writer failed locally.
    WriterFailure(path_crate_attempt_failure::TransportFailureKind),
}

/// One-slot ordered provider-data sender with async backpressure.
#[derive(Clone)]
struct InboundSender {
    /// Bounded provider-data lane.
    tx: Sender<InboundEvent>,
    /// Owner wake target shared with local controls.
    control: Arc<InboundControl>,
}

impl InboundSender {
    /// Sends one provider event, waiting asynchronously for the sole queue
    /// slot.
    async fn send(&self, event: InboundEvent) -> Result<(), ()> {
        self.tx.send(event).await.map_err(|_| ())?;
        self.control.notify_data();
        Ok(())
    }

    /// Sends one synthetic provider event from synchronous tests.
    #[cfg(test)]
    fn send_blocking(&self, event: InboundEvent) -> Result<(), ()> {
        self.tx.blocking_send(event).map_err(|_| ())?;
        self.control.notify_data();
        Ok(())
    }
}

/// One live WS connection to a Responses endpoint, as seen from the
/// provider's sync main loop.
///
/// The actual socket and `tungstenite` state machine live in two
/// tokio tasks (reader + writer) spawned at [`Self::connect`] time.
/// This struct just holds the channel ends and the abort handles —
/// `run_turn` is a thin sync wrapper that pushes the envelope onto
/// the outbound channel and pulls events off the inbound one.
pub struct WsConn {
    /// Sole lifetime owner of the selected reported-timing dispatch.
    reported_window: Option<Arc<reported_timing::Window>>,
    /// Optional owner-scoped read observations on the existing reader channel.
    message_read_timing: Arc<message_read_timing::MessageReadTiming>,
    /// Process-local diagnostic socket epoch, allocated lazily without routing
    /// use.
    diagnostic_epoch: Option<u64>,
    outbound_tx: UnboundedSender<WsCommand>,
    inbound_rx: Receiver<InboundEvent>,
    inbound_control: Arc<InboundControl>,
    /// Aborted on [`Drop`] so a `WsConn` falling out of scope cleanly
    /// tears down its background tasks. Cooperative cancellation via
    /// channel close would also work but adds latency on the path
    /// where we already know we want both tasks gone (the
    /// `is_recoverable_ws_error` retry path drops the conn
    /// immediately).
    reader_abort: AbortHandle,
    writer_abort: AbortHandle,
    /// Wall-clock time of the upgrade. Used by the pool to retire
    /// connections before the server's 60-minute hard cap fires
    /// mid-turn.
    pub opened_at: Instant,
    /// Bearer token the upgrade was authenticated with. The pool
    /// compares against the current resolved token on checkout — a
    /// mismatch means OAuth refreshed and this socket's auth is
    /// stale, so it gets dropped and reopened.
    pub bearer: String,
    /// Cached response id and exact represented prefix for this live socket.
    cached_response_anchor: Option<Box<CachedResponseAnchor>>,
    /// Successful cache-only response that may anchor one compatible real turn.
    prewarm_baseline: Option<Box<PrewarmBaseline>>,
    /// Bytes retained from the one discarded transport-repair attempt.
    carried_response_bytes: u64,
}

/// Allocate a process-monotonic socket observation; exhaustion stays unknown.
#[allow(
    deprecated,
    reason = "try_update requires Rust 1.95, newer than the workspace MSRV"
)]
fn next_diagnostic_epoch() -> Option<u64> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}

/// Exact request shape and lowered input accepted by one cache-only response.
struct PrewarmBaseline {
    /// Provider response id valid only on this live socket.
    response_id: String,
    /// Canonical non-input request fields, excluding the prewarm-only flag.
    fingerprint: serde_json::Value,
    /// The warmed developer prompt must match even when the input prefix was
    /// empty.
    system_prompt_hash: blake3::Hash,
    /// Exact lowered source prefix before any wire-size omissions. As with an
    /// ordinary anchor, reuse pins the accepted projection on this socket.
    input_prefix: Vec<serde_json::Value>,
}

pub(super) struct WsTurnResult {
    pub state: StreamState,
    pub request_body: Option<serde_json::Value>,
}

pub(super) fn recorded_request_body(
    envelope: &impl serde::Serialize,
    recording: bool,
) -> Result<Option<serde_json::Value>, LlmError> {
    if !recording {
        return Ok(None);
    }
    let mut request_body = serde_json::to_value(envelope).map_err(LlmError::Json)?;
    super::redact_image_data_urls(&mut request_body);
    Ok(Some(request_body))
}

impl WsConn {
    /// Reports a finished reader without consuming queued provider events.
    ///
    /// A running reader is not proof of transport health: closure can race this
    /// observation or remain undetected. Turn-time repair still owns those
    /// cases.
    pub(super) fn reader_is_finished(&self) -> bool {
        self.reader_abort.is_finished()
    }

    /// An idle ping can fail before the reader observes closure.
    pub(super) fn writer_is_finished(&self) -> bool {
        self.writer_abort.is_finished()
    }

    /// Drains local controls before provider data, preserving coalesced
    /// failures.
    fn check_inbound_control(&self, abort: &mut impl TurnAbort) -> Result<(), LlmError> {
        while let Some(control) = self.inbound_control.take() {
            match control {
                InboundControlEvent::Abort if abort.is_aborted() => {
                    return Err(LlmError::Canceled);
                }
                InboundControlEvent::Abort => {}
                InboundControlEvent::WriterFailure(kind) => {
                    return Err(writer_failure_error(kind));
                }
            }
        }
        Ok(())
    }

    /// Open a fresh connection and perform the WS upgrade. Spawns
    /// the reader and writer tasks on the shared runtime so the
    /// connection is immediately ready to serve a turn — and
    /// already auto-pongs any server-initiated `Ping` even before
    /// the first `run_turn` call.
    ///
    /// `thread_id` is the prompt-cache UUID for the request bucket; it is sent
    /// as both `session-id` and `thread-id` on the upgrade.
    ///
    /// # Errors
    ///
    /// Returns typed cancellation, reloadable configuration, outbound
    /// route/phase/category, or provider HTTP rejection errors. The 30-second
    /// upgrade deadline is `Outbound(Deadline)`, while malformed negotiation is
    /// `Outbound(Protocol)`.
    pub fn connect(
        config: &ResponsesConfig,
        thread_id: &str,
        network: &tau_provider::OutboundNetworkPolicy,
        abort: &mut impl TurnAbort,
    ) -> Result<Self, LlmError> {
        Self::connect_with_timeout(config, thread_id, network, abort, CONNECT_TIMEOUT)
    }

    pub(super) fn connect_with_timeout(
        config: &ResponsesConfig,
        thread_id: &str,
        network: &tau_provider::OutboundNetworkPolicy,
        abort: &mut impl TurnAbort,
        timeout: Duration,
    ) -> Result<Self, LlmError> {
        let request = build_request(config, thread_id)?;
        // Both the upgrade and its outer deadline must use the selected route.
        // Unix policy validates the HTTP upgrade URL rather than a WS scheme.
        let local = config
            .forwarded_socket
            .clone()
            .map(tau_provider::OutboundNetworkPolicy::for_unix_socket);
        let network = local.as_ref().unwrap_or(network);
        let http_url = super::responses_url(&config.base_url);
        let target = if local.is_some() {
            http_url.clone()
        } else {
            request.uri().to_string()
        };
        let bearer = config.api_key.clone();
        let runtime = ws_runtime::handle();
        let (ws, _response) = wait_for_connect(
            &runtime,
            abort,
            timeout,
            connect_with_policy(request, network, &http_url, &target, local.is_some()),
        )
        .map_err(|error| map_connect_wait_error(error, network, &target))?;

        let (sink, stream) = ws.split();
        let diagnostic_epoch = next_diagnostic_epoch();
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (inbound_tx, inbound_rx) = mpsc::channel(1);
        let inbound_control = Arc::new(InboundControl::new());
        let message_read_timing = Arc::new(message_read_timing::MessageReadTiming::default());
        let inbound_sender = InboundSender {
            tx: inbound_tx,
            control: Arc::clone(&inbound_control),
        };
        let reader_abort = runtime
            .spawn(read_loop(
                stream,
                inbound_sender,
                diagnostic_epoch,
                Arc::clone(&message_read_timing),
            ))
            .abort_handle();
        let writer_abort = runtime
            .spawn(write_loop(
                sink,
                outbound_rx,
                Arc::clone(&inbound_control),
                WEBSOCKET_CONTROL_PING_INTERVAL,
                diagnostic_epoch,
                request_difference::harness_protocol(),
                submit_provider_debug_capture,
            ))
            .abort_handle();

        Ok(Self {
            reported_window: None,
            message_read_timing,
            diagnostic_epoch,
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
        })
    }

    /// Send one `response.create` envelope and stream events back
    /// until `response.completed` / `response.done`. Returns the
    /// accumulated [`StreamState`]; leaves the socket open for the
    /// next turn.
    ///
    /// A cached-socket close before semantic output may spend the logical
    /// attempt's sole fresh-socket repair. Parsed model output prohibits
    /// replay; the typed attempt surfaces it so the extension clears
    /// tentative output. Transport bytes from a discarded repair remain
    /// cumulative.
    #[expect(
        clippy::too_many_arguments,
        reason = "transport lifecycle callbacks remain separate typed boundaries"
    )]
    pub(super) fn run_turn(
        &mut self,
        config: &ResponsesConfig,
        agent_prompt_id: &str,
        request: &PromptPayload<'_>,
        correlation: Option<crate::attempt_failure::DispatchCorrelation>,
        recording_stream: Option<&mut ProviderRawEventStream>,
        abort: &mut impl TurnAbort,
        on_dispatched: &mut impl FnMut(Instant),
        on_update: &mut impl FnMut(&StreamState),
    ) -> Result<WsTurnResult, LlmError> {
        self.run_response(
            config,
            agent_prompt_id,
            request,
            correlation,
            recording_stream,
            ResponseMode::Ordinary,
            abort,
            on_dispatched,
            on_update,
            &mut None,
        )
    }

    /// Sends one native standalone-compaction envelope through the compact-only
    /// original-event parser.
    #[expect(
        clippy::too_many_arguments,
        reason = "transport lifecycle callbacks remain separate typed boundaries"
    )]
    pub(super) fn run_compact(
        &mut self,
        config: &ResponsesConfig,
        agent_prompt_id: &str,
        request: &PromptPayload<'_>,
        correlation: Option<crate::attempt_failure::DispatchCorrelation>,
        recording_stream: Option<&mut ProviderRawEventStream>,
        abort: &mut impl TurnAbort,
        on_dispatched: &mut impl FnMut(Instant),
        on_update: &mut impl FnMut(&StreamState),
    ) -> Result<WsTurnResult, LlmError> {
        self.run_response(
            config,
            agent_prompt_id,
            request,
            correlation,
            recording_stream,
            ResponseMode::Compact,
            abort,
            on_dispatched,
            on_update,
            &mut None,
        )
    }

    /// Runs one envelope with an explicitly selected response parser.
    #[expect(
        clippy::too_many_arguments,
        reason = "transport lifecycle callbacks remain separate typed boundaries"
    )]
    pub(super) fn run_response(
        &mut self,
        config: &ResponsesConfig,
        agent_prompt_id: &str,
        request: &PromptPayload<'_>,
        correlation: Option<crate::attempt_failure::DispatchCorrelation>,
        recording_stream: Option<&mut ProviderRawEventStream>,
        response_mode: ResponseMode,
        abort: &mut impl TurnAbort,
        on_dispatched: &mut impl FnMut(Instant),
        on_update: &mut impl FnMut(&StreamState),
        private_trace: &mut Option<private_trace::AttemptTrace>,
    ) -> Result<WsTurnResult, LlmError> {
        self.run_response_with_capture_submit_observed(
            config,
            agent_prompt_id,
            request,
            correlation,
            recording_stream,
            response_mode,
            abort,
            on_dispatched,
            on_update,
            private_trace,
            tau_provider::debug_capture_writer::submit_provider_debug_capture,
        )
    }

    /// Runs one response with an injected capture sink and no private stage
    /// observation, preserving the focused test seam.
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "the injected sink observes the existing transport lifecycle"
    )]
    fn run_response_with_capture_submit(
        &mut self,
        config: &ResponsesConfig,
        agent_prompt_id: &str,
        request: &PromptPayload<'_>,
        correlation: Option<crate::attempt_failure::DispatchCorrelation>,
        recording_stream: Option<&mut ProviderRawEventStream>,
        response_mode: ResponseMode,
        abort: &mut impl TurnAbort,
        on_dispatched: &mut impl FnMut(Instant),
        on_update: &mut impl FnMut(&StreamState),
        capture_submit: impl FnMut(tau_provider::debug_capture_writer::ProviderDebugCapture),
    ) -> Result<WsTurnResult, LlmError> {
        self.run_response_with_capture_submit_observed(
            config,
            agent_prompt_id,
            request,
            correlation,
            recording_stream,
            response_mode,
            abort,
            on_dispatched,
            on_update,
            &mut None,
            capture_submit,
        )
    }

    /// Select the physical input on the checked-out socket. The ordinary
    /// builder already verifies the response ID, system and canonical history.
    fn live_envelope(
        &mut self,
        config: &ResponsesConfig,
        request: &PromptPayload<'_>,
        response_mode: ResponseMode,
    ) -> super::WsResponseCreate {
        let anchor = self.cached_response_anchor.as_deref();
        let mut envelope = build_ws_envelope(config, request, anchor, None);
        let ordinary = response_mode == ResponseMode::Ordinary;
        if envelope.body.previous_response_id.is_some()
            && (envelope.body.compact_shape.is_none()
                || envelope.body.compact_shape != anchor.and_then(|a| a.compact_shape))
        {
            if ordinary {
                // Keep ordinary chaining unchanged, but a mixed chain cannot
                // establish compact compatibility again until a full replay.
                envelope.body.compact_shape = None;
            } else {
                envelope = build_ws_envelope(config, request, None, None);
            }
        }
        if let Some(baseline) = self.prewarm_baseline.take()
            && ordinary
            && anchor.is_none()
            && prewarm_compatible(&baseline, &envelope, request.system_prompt)
        {
            envelope.body.previous_response_id = Some(baseline.response_id);
            envelope.body.input.drain(..baseline.input_prefix.len());
        }
        envelope
    }

    /// Runs one response with an injected debug-capture sink for deterministic
    /// transport-boundary verification.
    #[expect(
        clippy::too_many_arguments,
        reason = "the injected sink observes the existing transport lifecycle"
    )]
    fn run_response_with_capture_submit_observed(
        &mut self,
        config: &ResponsesConfig,
        agent_prompt_id: &str,
        request: &PromptPayload<'_>,
        correlation: Option<crate::attempt_failure::DispatchCorrelation>,
        recording_stream: Option<&mut ProviderRawEventStream>,
        response_mode: ResponseMode,
        abort: &mut impl TurnAbort,
        on_dispatched: &mut impl FnMut(Instant),
        on_update: &mut impl FnMut(&StreamState),
        private_trace: &mut Option<private_trace::AttemptTrace>,
        mut capture_submit: impl FnMut(tau_provider::debug_capture_writer::ProviderDebugCapture),
    ) -> Result<WsTurnResult, LlmError> {
        super::require_resolved_images(config, request.context)?;
        let lowering_started = private_trace::started(private_trace);
        let anchor_was_available =
            self.cached_response_anchor.is_some() || self.prewarm_baseline.is_some();
        let mut envelope = self.live_envelope(config, request, response_mode);
        // VCR matches exact request bytes without socket-local catalog
        // history. Record a reproducible full replay across Lite changes.
        if recording_stream.is_some()
            && envelope.body.previous_response_id.is_some()
            && let Some(anchor) = self.cached_response_anchor.as_ref()
            && anchor.lite_tools != envelope.body.lite_tools
        {
            envelope = build_ws_envelope(config, request, None, None);
        }
        omit_oversized_media(&mut envelope)?;
        if let (Some(trace), Some(started)) = (private_trace.as_mut(), lowering_started) {
            trace.lowering_finished_from(started);
        }
        let request_body = recorded_request_body(&envelope, recording_stream.is_some())?;
        let _compact_diagnostic_span = (response_mode == ResponseMode::Compact).then(|| {
            tracing::info_span!(
                target: crate::LOG_TARGET,
                "native_compact_envelope",
                logical_attempt = correlation.as_ref().map(|c| c.logical_attempt()),
                wire_dispatch_index = correlation.as_ref().map(|c| c.wire_dispatch_index()),
            )
            .entered()
        });
        let diagnostic = correlation.as_ref().and_then(|correlation| {
            let attempt = correlation.diagnostic.clone()?;
            if self.diagnostic_epoch.is_none() {
                self.diagnostic_epoch = next_diagnostic_epoch();
            }
            Some(crate::cache_diagnostic::DispatchEvidence {
                attempt,
                fields: crate::cache_diagnostic::dispatch_fields(
                    config,
                    request,
                    crate::cache_diagnostic::RequestShape {
                        input_count: envelope.body.input.len(),
                        previous_response_present: envelope.body.previous_response_id.is_some(),
                        anchor_was_available,
                        connection_epoch: self.diagnostic_epoch,
                        reasoning_selector: envelope.body.reasoning.as_ref().and_then(|r| r.effort),
                        service_tier: envelope.body.service_tier,
                    },
                    correlation.repair_used,
                    correlation.repair_reason,
                    correlation.connection_state,
                ),
            })
        });
        let tap = &self.message_read_timing.reported;
        tap.select(
            &mut self.reported_window,
            request,
            agent_prompt_id,
            response_mode,
            correlation.as_ref(),
        );
        let mut request_captured = false;
        let mut response_capture = ResponseCapture::selected(request.debug_provider_requests);
        let mut on_transport_dispatch = |bytes| {
            if let Some(diagnostic) = &diagnostic {
                diagnostic.dispatched(bytes);
            }
        };
        let mut after_transport_dispatch = |envelope: &super::WsResponseCreate| {
            request_captured = true;
            super::maybe_debug_submit_provider_request_with(
                agent_prompt_id,
                config,
                request,
                tau_proto::ProviderBackendTransport::Websocket,
                correlation.clone(),
                envelope,
                &mut capture_submit,
            );
        };
        let result = self.run_envelope_with_timeouts(
            agent_prompt_id,
            &envelope,
            EnvelopeExecution {
                request_identity: RequestIdentity::selected(
                    request.debug_provider_requests,
                    request.session_id,
                    agent_prompt_id,
                    correlation.as_ref(),
                ),
                on_transport_dispatch: Some(&mut on_transport_dispatch),
                after_transport_dispatch: Some(&mut after_transport_dispatch),
                recording_stream,
                response_capture: response_capture.as_mut(),
                evidence_mode: if request.debug_provider_requests {
                    path_crate_attempt_failure::ProviderEvidenceMode::Persistent
                } else {
                    path_crate_attempt_failure::ProviderEvidenceMode::LiveOnly
                },
                timeouts: EnvelopeTimeouts {
                    idle: inference_idle_timeout(config, response_mode),
                    absolute: None,
                },
                response_mode,
            },
            abort,
            on_dispatched,
            on_update,
            private_trace,
        );
        // Preserve exact unsent-request evidence without inventing a dispatch.
        if !request_captured {
            super::maybe_debug_submit_provider_request_with(
                agent_prompt_id,
                config,
                request,
                tau_proto::ProviderBackendTransport::Websocket,
                correlation
                    .clone()
                    .map(path_crate_attempt_failure::DispatchCorrelation::undispatched),
                &envelope,
                &mut capture_submit,
            );
        }
        if let Some(capture) = response_capture {
            let correlation = correlation.map(|correlation| {
                if request_captured {
                    correlation
                } else {
                    correlation.undispatched()
                }
            });
            capture.submit(
                agent_prompt_id,
                request,
                correlation.as_ref(),
                response_mode,
                &result,
                &mut capture_submit,
            );
        }
        // Give exact response evidence first admission to the shared FIFO.
        if let Some(window) = &self.reported_window {
            if let Ok(state) = &result {
                window.bind(state);
            } else {
                self.message_read_timing
                    .reported
                    .disable(&mut self.reported_window);
            }
        }
        let state = result?;
        // Neither a native replacement nor a private narrative represents
        // the installed context. Even an unusable summary retires the anchor.
        self.cached_response_anchor = state
            .response_id
            .as_ref()
            .filter(|_| response_mode == ResponseMode::Ordinary)
            .and_then(|response_id| {
                let mut represented_prefix = request.context.flatten();
                represented_prefix.extend(state.output_items_snapshot());
                let mut anchor = CachedResponseAnchor::new_with_input_tokens(
                    request.system_prompt,
                    response_id.clone(),
                    &represented_prefix,
                    state.input_tokens,
                )?;
                anchor.compact_shape = envelope.body.compact_shape;
                anchor.lite_tools = envelope.body.lite_tools.take();
                Some(Box::new(anchor))
            });
        Ok(WsTurnResult {
            state,
            request_body,
        })
    }

    /// Sends one non-generating prewarm envelope with an absolute response
    /// bound.
    ///
    /// No Tau-visible response events are emitted. `abort` wakes a silent peer
    /// and the response wait ends after 30 seconds regardless of nonterminal
    /// provider activity.
    pub fn run_prewarm(
        &mut self,
        config: &ResponsesConfig,
        request: &PromptPayload<'_>,
        abort: &mut impl TurnAbort,
        deadline: Option<Instant>,
    ) -> Result<StreamState, LlmError> {
        self.run_prewarm_observed(config, request, abort, deadline, None)
    }

    /// Retain only scalar observations at the unchanged warm enqueue boundary.
    pub(crate) fn run_prewarm_observed(
        &mut self,
        config: &ResponsesConfig,
        request: &PromptPayload<'_>,
        abort: &mut impl TurnAbort,
        deadline: Option<Instant>,
        observation: Option<&mut WarmObservation>,
    ) -> Result<StreamState, LlmError> {
        super::require_resolved_images(config, request.context)?;
        self.message_read_timing
            .reported
            .disable(&mut self.reported_window);
        let mut envelope = build_ws_envelope(config, request, None, Some(false));
        let baseline_shape = prewarm_shape(&envelope);
        omit_oversized_media(&mut envelope)?;
        let response_timeout = deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(PREWARM_RESPONSE_TIMEOUT);
        if response_timeout.is_zero() {
            return Err(LlmError::HttpStatus(
                0,
                "websocket prewarm response timeout".to_owned(),
            ));
        }
        let dispatch = observation.as_ref().map(|observation| {
            if self.diagnostic_epoch.is_none() {
                self.diagnostic_epoch = next_diagnostic_epoch();
            }
            observation.dispatch(
                config,
                request,
                crate::cache_diagnostic::RequestShape {
                    input_count: envelope.body.input.len(),
                    previous_response_present: envelope.body.previous_response_id.is_some(),
                    anchor_was_available: false,
                    connection_epoch: self.diagnostic_epoch,
                    reasoning_selector: envelope.body.reasoning.as_ref().and_then(|r| r.effort),
                    service_tier: envelope.body.service_tier,
                },
            )
        });
        let mut on_dispatch = |bytes| {
            if let Some(dispatch) = &dispatch {
                dispatch.dispatched(bytes);
            }
        };
        let mut parsed = false;
        let result = self.run_envelope_with_timeouts(
            "<prewarm>",
            &envelope,
            EnvelopeExecution {
                request_identity: None,
                on_transport_dispatch: Some(&mut on_dispatch),
                after_transport_dispatch: None,
                recording_stream: None,
                response_capture: None,
                evidence_mode: path_crate_attempt_failure::ProviderEvidenceMode::LiveOnly,
                timeouts: EnvelopeTimeouts {
                    idle: response_timeout,
                    absolute: Some(response_timeout),
                },
                response_mode: ResponseMode::Ordinary,
            },
            abort,
            &mut |_| {},
            &mut |state| {
                parsed |= state.has_semantic_progress();
            },
            &mut None,
        );
        if let Some(observation) = observation {
            observation.progress(parsed);
        }
        let state = result?;
        self.cached_response_anchor = None;
        self.prewarm_baseline = state.response_id.clone().map(|response_id| {
            Box::new(PrewarmBaseline {
                response_id,
                fingerprint: baseline_shape.0,
                system_prompt_hash: blake3::hash(request.system_prompt.as_bytes()),
                input_prefix: baseline_shape.1,
            })
        });
        Ok(state)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "private observation follows envelope ownership"
    )]
    fn run_envelope_with_timeouts(
        &mut self,
        agent_prompt_id: &str,
        envelope: &super::WsResponseCreate,
        mut execution: EnvelopeExecution<'_>,
        abort: &mut impl TurnAbort,
        on_dispatched: &mut impl FnMut(Instant),
        on_update: &mut impl FnMut(&StreamState),
        private_trace: &mut Option<private_trace::AttemptTrace>,
    ) -> Result<StreamState, LlmError> {
        let mut diagnostics = EnvelopeDiagnostics::new(
            agent_prompt_id,
            self.diagnostic_epoch,
            execution.timeouts.idle,
            self.message_read_timing.activate(),
        );
        let mut dispatch_attempted = false;
        let dispatch_result = serialize_and_enqueue_envelope_observed(
            envelope,
            abort,
            on_dispatched,
            private_trace,
            |text| {
                dispatch_attempted = true;
                if let Some(observe) = execution.on_transport_dispatch.as_mut() {
                    observe(text.len());
                }
                self.outbound_tx
                    .send(WsCommand::SendText(text, execution.request_identity.take()))
                    .map_err(|_| {
                        LlmError::HttpStatus(0, "stream error: ws writer task gone".to_owned())
                            .observed(
                                path_crate_attempt_failure::AttemptFailureEvidence::transport(
                                    path_crate_attempt_failure::TransportPhase::Send,
                                    true,
                                    path_crate_attempt_failure::TransportFailureKind::Send,
                                ),
                            )
                    })
            },
        );
        if dispatch_attempted && let Some(capture) = execution.after_transport_dispatch.as_mut() {
            let started = private_trace::started(private_trace);
            capture(envelope);
            if let (Some(trace), Some(started)) = (private_trace.as_mut(), started) {
                trace.capture_finished(started);
            }
        }
        if let Err(error) = dispatch_result {
            diagnostics.set_outcome(Outcome::dispatch_error(&error, dispatch_attempted));
            return Err(error);
        }

        let mut state = StreamState::new();
        let mut reasoning_item_run = (execution.response_mode == ResponseMode::Ordinary
            && envelope.generate != Some(false))
        .then(ReasoningItemRun::default);
        let mut compact_shape =
            (execution.response_mode == ResponseMode::Compact).then(CompactStreamShape::default);
        state.provider_evidence_mode = execution.evidence_mode;
        state.carry_transport_response_bytes(std::mem::take(&mut self.carried_response_bytes));
        let turn_started_at = Instant::now();
        let mut last_event_at = Instant::now();
        self.inbound_control.register_waiter();
        let _abort_waker = {
            let inbound_control = Arc::clone(&self.inbound_control);
            abort.register_waker(Arc::new(move || {
                inbound_control.notify_abort();
            }))
        };
        loop {
            if abort.is_aborted() {
                diagnostics.set_outcome(Outcome::Canceled);
                return Err(LlmError::Canceled);
            }
            if execution
                .timeouts
                .absolute
                .is_some_and(|timeout| timeout <= turn_started_at.elapsed())
            {
                diagnostics.set_outcome(Outcome::AbsoluteTimeout);
                return Err(LlmError::HttpStatus(
                    0,
                    "websocket prewarm response timeout".to_owned(),
                ));
            }
            let remaining = execution
                .timeouts
                .idle
                .saturating_sub(last_event_at.elapsed())
                .min(
                    execution
                        .timeouts
                        .absolute
                        .map(|timeout| timeout.saturating_sub(turn_started_at.elapsed()))
                        .unwrap_or(Duration::MAX),
                );
            let wait = remaining.min(Duration::from_secs(1));
            if let Err(error) = self.check_inbound_control(abort) {
                diagnostics.set_outcome(if matches!(error.root_error(), LlmError::Canceled) {
                    Outcome::Canceled
                } else {
                    Outcome::WriterFailure
                });
                return Err(error);
            }
            let event = match self.inbound_rx.try_recv() {
                Ok(event) => {
                    // A control arriving concurrently with this dequeue
                    // wins.
                    if abort.is_aborted() {
                        diagnostics.set_outcome(Outcome::Canceled);
                        return Err(LlmError::Canceled);
                    }
                    if let Err(error) = self.check_inbound_control(abort) {
                        diagnostics.set_outcome(
                            if matches!(error.root_error(), LlmError::Canceled) {
                                Outcome::Canceled
                            } else {
                                Outcome::WriterFailure
                            },
                        );
                        return Err(error);
                    }
                    event
                }
                Err(TryRecvError::Empty) if last_event_at.elapsed() < execution.timeouts.idle => {
                    thread::park_timeout(wait);
                    // Provider-owned response liveness is deadline-driven,
                    // not upstream-event-driven.
                    // Wake the outer sampled emitter
                    // during quiet WebSocket waits; it enforces the 1Hz
                    // cadence.
                    on_update(&state);
                    continue;
                }
                Err(TryRecvError::Empty) => {
                    diagnostics.set_outcome(Outcome::ResponseIdleTimeout);
                    return Err(stream_idle_timeout_error(
                        tau_proto::ProviderBackendTransport::Websocket,
                        agent_prompt_id,
                        turn_started_at,
                        last_event_at,
                        execution.timeouts.idle,
                        &state,
                        None,
                    )
                    .observed(
                        path_crate_attempt_failure::AttemptFailureEvidence::transport(
                            path_crate_attempt_failure::TransportPhase::ResponseStream,
                            true,
                            path_crate_attempt_failure::TransportFailureKind::IdleTimeout,
                        ),
                    ));
                }
                Err(TryRecvError::Disconnected) => {
                    diagnostics.set_outcome(Outcome::ReaderTaskGone);
                    return Err(LlmError::HttpStatus(
                        0,
                        "stream error: ws reader task gone".to_owned(),
                    )
                    .observed(
                        path_crate_attempt_failure::AttemptFailureEvidence::transport(
                            path_crate_attempt_failure::TransportPhase::ResponseStream,
                            true,
                            path_crate_attempt_failure::TransportFailureKind::Read,
                        ),
                    ));
                }
            };
            match event {
                InboundEvent::Event { text, read } => {
                    if let Some(capture) = execution.response_capture.as_mut() {
                        capture.record(text.as_ref());
                    }
                    let read_at = diagnostics.read_at(read);
                    if let Some(trace) = private_trace.as_mut() {
                        if let Some(read_at) = read_at {
                            trace.text_message_read(read_at);
                        }
                        trace.first_input(text.len());
                    }
                    let now = Instant::now();
                    let delta = now.saturating_duration_since(last_event_at);
                    last_event_at = now;
                    let Some(_) = checked_attempt_response_bytes(
                        state.transport_response_bytes(),
                        text.len(),
                    ) else {
                        self.reader_abort.abort();
                        self.writer_abort.abort();
                        diagnostics.set_outcome(Outcome::ResponseResourceLimit);
                        return Err(LlmError::ResponseResourceLimit);
                    };
                    state.record_transport_response_bytes(text.len());
                    diagnostics.record_frame(text.len(), read_at, now);
                    on_update(&state);
                    if let Some(stream) = execution.recording_stream.as_deref_mut() {
                        record_provider_raw_event_after(stream, delta, text.to_string())?;
                    }
                    let decode_started = private_trace::started(private_trace);
                    let decoded = match DecodedEvent::decode(text.as_ref()) {
                        Ok(decoded) => decoded,
                        Err(error) => {
                            if let Some(capture) = execution.response_capture.as_mut() {
                                capture.decode_failed(&error);
                            }
                            if let (Some(trace), Some(started)) =
                                (private_trace.as_mut(), decode_started)
                            {
                                trace.decoded(started, false);
                            }
                            diagnostics.set_outcome(Outcome::MalformedText);
                            tracing::warn!(
                                target: crate::LOG_TARGET,
                                agent_prompt_id,
                                stage = "decode",
                                error = %error,
                                "provider text decoding failed; inspect private received_response capture",
                            );
                            return Err(malformed_text_error(text.len()));
                        }
                    };
                    if let (Some(trace), Some(started)) = (private_trace.as_mut(), decode_started) {
                        trace.decoded(started, false);
                        trace.decoded_payload();
                    }
                    if let Some(shape) = compact_shape.as_mut() {
                        shape.validate_observed(decoded.value(), agent_prompt_id).inspect_err(|error| {
                            tracing::warn!(
                                target: crate::LOG_TARGET,
                                agent_prompt_id,
                                stage = "compact_shape_validation",
                                error = %error,
                                "native compaction response rejected; inspect private received_response capture",
                            );
                        })?;
                        state.compact_progress_updates = shape.progress_updates;
                        on_update(&state);
                        if shape.is_ignored_notification(decoded.value()) {
                            diagnostics.record_disposition(super::ParsedEventDisposition::Unknown);
                            continue;
                        }
                    }
                    if execution.response_mode == ResponseMode::LocalSummary {
                        crate::local_compaction::validate_event(decoded.value())?;
                        if crate::local_compaction::ignore_event(decoded.value(), &mut state) {
                            continue;
                        }
                    }
                    observe_associated_timing_milestone(private_trace, decoded.value(), read_at);
                    let mut observed_update = |state: &StreamState| {
                        if state.has_timed_semantic_output()
                            && let Some(trace) = private_trace.as_mut()
                        {
                            trace.semantic_qualified();
                        }
                        on_update(state);
                    };
                    let application = apply_ws_json_event_observed_with_limit(
                        &mut state,
                        decoded.value(),
                        decoded.raw_item(),
                        MAX_RETAINED_STATE_BYTES,
                        &mut observed_update,
                    )
                    .and_then(|application| {
                        if let Some(run) = reasoning_item_run.as_mut() {
                            run.observe(&state, decoded.value())?;
                        }
                        Ok(application)
                    });
                    let limit_outcome = match &application {
                        Err(LlmError::ResponseResourceLimit) => {
                            Some(Outcome::ResponseResourceLimit)
                        }
                        Err(LlmError::ReasoningItemRunLimit) => {
                            Some(Outcome::ReasoningItemRunLimit)
                        }
                        _ => None,
                    };
                    if let Some(outcome) = limit_outcome {
                        self.reader_abort.abort();
                        self.writer_abort.abort();
                        diagnostics.set_outcome(outcome);
                    }
                    let application = application?;
                    observe_accepted_timing_milestones(private_trace, decoded.value());
                    diagnostics.record_disposition(application.disposition);
                    if application.terminal {
                        if let Some(trace) = private_trace.as_mut() {
                            trace.terminal();
                        }
                        diagnostics.set_outcome(Outcome::Completed);
                        return Ok(state);
                    }
                }
                InboundEvent::Closed { termination } => {
                    diagnostics.set_outcome(Outcome::WebSocketClosed);
                    let evidence = path_crate_attempt_failure::AttemptFailureEvidence::transport(
                        path_crate_attempt_failure::TransportPhase::ResponseStream,
                        true,
                        path_crate_attempt_failure::TransportFailureKind::WebSocketTermination(
                            termination.clone(),
                        ),
                    );
                    return Err(LlmError::WsClosed(termination).observed(evidence));
                }
                InboundEvent::FrameFailure(frame) => {
                    diagnostics.set_outcome(Outcome::FrameFailure);
                    state.record_transport_response_bytes(frame.response_bytes());
                    on_update(&state);
                    let evidence = path_crate_attempt_failure::AttemptFailureEvidence::transport(
                        path_crate_attempt_failure::TransportPhase::ResponseStream,
                        true,
                        path_crate_attempt_failure::TransportFailureKind::Frame(frame),
                    );
                    return Err(LlmError::HttpStatus(
                        0,
                        "stream error: websocket transport failed".to_owned(),
                    )
                    .observed(evidence));
                }
                InboundEvent::Error { kind } => {
                    diagnostics.set_outcome(Outcome::ReaderFailure);
                    let evidence = path_crate_attempt_failure::AttemptFailureEvidence::transport(
                        path_crate_attempt_failure::TransportPhase::ResponseStream,
                        true,
                        kind,
                    );
                    return Err(LlmError::HttpStatus(
                        0,
                        "stream error: websocket transport failed".to_owned(),
                    )
                    .observed(evidence));
                }
                InboundEvent::ResourceLimit => {
                    self.reader_abort.abort();
                    self.writer_abort.abort();
                    diagnostics.set_outcome(Outcome::ResponseResourceLimit);
                    return Err(LlmError::ResponseResourceLimit);
                }
            }
        }
    }

    /// Carries transport bytes into the immediately following repair attempt.
    pub(super) fn carry_response_bytes(&mut self, bytes: u64) {
        self.carried_response_bytes = bytes;
    }
}

/// Keep the requested idle setting confined to ordinary inference.
fn inference_idle_timeout(config: &ResponsesConfig, mode: ResponseMode) -> Duration {
    match mode {
        ResponseMode::Ordinary => config.application_idle_timeout,
        ResponseMode::Compact | ResponseMode::LocalSummary => TURN_EVENT_TIMEOUT,
    }
}

/// Record cheap first-seen milestones from the event already decoded by the
/// synchronous response owner.
fn observe_associated_timing_milestone(
    private_trace: &mut Option<private_trace::AttemptTrace>,
    event: &serde_json::Value,
    read_at: Option<Instant>,
) {
    let Some(trace) = private_trace.as_mut() else {
        return;
    };
    let event_type = event["type"].as_str().unwrap_or("");
    if event_type.starts_with("response.") {
        trace.associated_event();
        if let Some(read_at) = read_at {
            trace.associated_message_read(read_at);
        }
    }
}

/// Record accepted first-seen milestones only after parser application
/// succeeds.
fn observe_accepted_timing_milestones(
    private_trace: &mut Option<private_trace::AttemptTrace>,
    event: &serde_json::Value,
) {
    let Some(trace) = private_trace.as_mut() else {
        return;
    };
    let event_type = event["type"].as_str().unwrap_or("");
    match event_type {
        "response.output_text.delta"
            if event["delta"]
                .as_str()
                .is_some_and(|value| !value.is_empty()) =>
        {
            trace.text_delta();
        }
        "response.reasoning_summary_text.delta"
            if event["delta"]
                .as_str()
                .is_some_and(|value| !value.is_empty()) =>
        {
            trace.reasoning_delta();
        }
        "response.output_item.done"
            if matches!(
                event["item"]["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            ) =>
        {
            trace.actionable_item();
        }
        _ => {}
    }
}

fn prewarm_shape(
    envelope: &super::WsResponseCreate,
) -> (serde_json::Value, Vec<serde_json::Value>) {
    let mut value = serde_json::to_value(envelope).expect("Responses envelope serializes");
    let object = value
        .as_object_mut()
        .expect("Responses envelope serializes as an object");
    let input = object
        .remove("input")
        .and_then(|input| input.as_array().cloned())
        .unwrap_or_default();
    object.remove("generate");
    object.remove("previous_response_id");
    (value, input)
}

fn prewarm_compatible(
    baseline: &PrewarmBaseline,
    envelope: &super::WsResponseCreate,
    system_prompt: &str,
) -> bool {
    if baseline.system_prompt_hash != blake3::hash(system_prompt.as_bytes()) {
        return false;
    }
    let (fingerprint, input) = prewarm_shape(envelope);
    fingerprint == baseline.fingerprint
        && input.len() >= baseline.input_prefix.len()
        && input[..baseline.input_prefix.len()] == baseline.input_prefix
}

/// Where connection setup returned a failure, not an inferred wire phase.
#[derive(Debug)]
enum ConnectStage {
    Configure,
    // Reqwest marked establishment as failed, but the peer and subphase can be
    // hidden.
    ConnectionEstablishment,
    // Reqwest send includes local request construction and response parsing.
    UpgradeRequestExchange,
    UpgradeResponse,
    ValidateUpgrade,
    AcquireUpgradedStream,
    // The outer deadline does not identify the step still in flight.
    ConnectWindow,
}

/// Dial one dedicated relay connection using the ordinary upgrade and transport
/// policy.
pub(super) async fn connect_relay(
    config: &ResponsesConfig,
    thread: &str,
    network: &tau_provider::OutboundNetworkPolicy,
) -> Result<SharedStream, (u16, Option<u64>)> {
    let request = build_request(config, thread).map_err(|_| (503, None))?;
    let local = config
        .forwarded_socket
        .clone()
        .map(tau_provider::OutboundNetworkPolicy::for_unix_socket);
    let url = super::responses_url(&config.base_url);
    let target = if local.is_some() {
        url.clone()
    } else {
        request.uri().to_string()
    };
    let connect = connect_with_policy(
        request,
        local.as_ref().unwrap_or(network),
        &url,
        &target,
        true,
    );
    match path_tokio_time::timeout(CONNECT_TIMEOUT, connect).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err((_, tungstenite::Error::Http(response)))) => Err((
            response.status().as_u16(),
            upgrade_retry_after(response.headers()).map(|delay| delay.as_secs()),
        )),
        _ => Err((502, None)),
    }
}

async fn connect_with_policy(
    request: Request,
    network: &tau_provider::OutboundNetworkPolicy,
    http_url: &str,
    target: &str,
    without_retries: bool,
) -> Result<
    (SharedStream, path_tungstenite_handshake::client::Response),
    (ConnectStage, tungstenite::Error),
> {
    let key = request
        .headers()
        .get("sec-websocket-key")
        .cloned()
        .ok_or_else(|| {
            (
                ConnectStage::Configure,
                tungstenite::Error::Protocol(
                    path_tungstenite_error::ProtocolError::MissingSecWebSocketKey,
                ),
            )
        })?;
    let client = if without_retries {
        network.client_for_without_retries(target)
    } else {
        network.client_for(target)
    }
    .map_err(|error| connect_outbound_error(ConnectStage::Configure, error))?;
    let mut outbound = client.get(http_url).version(reqwest::Version::HTTP_11);
    for (name, value) in request.headers() {
        outbound = outbound.header(name, value);
    }
    let response = outbound.send().await.map_err(|error| {
        let stage = if error.is_connect() {
            ConnectStage::ConnectionEstablishment
        } else {
            ConnectStage::UpgradeRequestExchange
        };
        connect_outbound_error(
            stage,
            network.reqwest_error(target, tau_provider::OutboundPhase::Request, &error),
        )
    })?;
    let status = response.status();
    if status != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        if let Some(error) = network.proxy_response_error(target, status.as_u16()) {
            return Err(connect_outbound_error(ConnectStage::UpgradeResponse, error));
        }
        let mut rejection = path_tungstenite_http::Response::builder().status(status);
        // Forwarding transports preserve typed timing, never the provider's
        // private body or arbitrary response headers.
        if without_retries && let Some(delay) = response.headers().get(reqwest::header::RETRY_AFTER)
        {
            rejection = rejection.header(reqwest::header::RETRY_AFTER, delay);
        }
        return Err((
            ConnectStage::UpgradeResponse,
            tungstenite::Error::Http(Box::new(
                rejection.body(None).expect("valid provider status"),
            )),
        ));
    }
    let headers = response.headers();
    let upgrade_ok = headers
        .get("upgrade")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let connection_ok = headers
        .get("connection")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        });
    let expected_accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let accept_ok = headers
        .get("sec-websocket-accept")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == expected_accept);
    let negotiation_absent = !headers.contains_key("sec-websocket-extensions")
        && !headers.contains_key("sec-websocket-protocol");
    if !(upgrade_ok && connection_ok && accept_ok && negotiation_absent) {
        return Err(connect_outbound_error(
            ConnectStage::ValidateUpgrade,
            network.protocol_error(target, tau_provider::OutboundPhase::Request),
        ));
    }
    let response_headers = response.headers().clone();
    let upgraded = response.upgrade().await.map_err(|error| {
        connect_outbound_error(
            ConnectStage::AcquireUpgradedStream,
            network
                .protocol_error(target, tau_provider::OutboundPhase::Request)
                .with_reqwest_source(&error),
        )
    })?;
    let stream = WebSocketStream::from_raw_socket(
        upgraded,
        path_tungstenite_protocol::Role::Client,
        Some(websocket_config()),
    )
    .await;
    let mut handshake = path_tungstenite_http::Response::builder().status(status);
    *handshake
        .headers_mut()
        .expect("response builder exposes headers") = response_headers;
    Ok((stream, handshake.body(None).expect("valid response")))
}

fn connect_outbound_error(
    stage: ConnectStage,
    error: tau_provider::OutboundError,
) -> (ConnectStage, tungstenite::Error) {
    (
        stage,
        tungstenite::Error::Io(path_std_io::Error::other(error)),
    )
}

enum ConnectWaitError<E> {
    Canceled,
    Timeout,
    Connect(E),
}

fn map_connect_wait_error(
    error: ConnectWaitError<(ConnectStage, tungstenite::Error)>,
    network: &tau_provider::OutboundNetworkPolicy,
    target: &str,
) -> LlmError {
    let (stage, mapped) = match error {
        ConnectWaitError::Canceled => return LlmError::Canceled,
        ConnectWaitError::Timeout => (
            ConnectStage::ConnectWindow,
            LlmError::Outbound(
                network.deadline_error(target, tau_provider::OutboundPhase::Connect),
            )
            .observed(
                path_crate_attempt_failure::AttemptFailureEvidence::transport(
                    path_crate_attempt_failure::TransportPhase::PreUpgrade,
                    false,
                    path_crate_attempt_failure::TransportFailureKind::Outbound,
                ),
            ),
        ),
        ConnectWaitError::Connect((stage, error)) => {
            if let tungstenite::Error::Http(response) = &error {
                tracing::warn!(
                    target: crate::LOG_TARGET,
                    event = "codex_ws_connect_failed",
                    ?stage,
                    status = response.status().as_u16(),
                    "WebSocket connection failed",
                );
            }
            (stage, map_ws_connect_error(error))
        }
    };
    if let LlmError::Outbound(outbound) = mapped.root_error() {
        tracing::warn!(
            target: crate::LOG_TARGET,
            event = "codex_ws_connect_failed",
            route = ?outbound.route(),
            ?stage,
            kind = ?outbound.kind(),
            source_kind = ?outbound.source_kind(),
            raw_os_error = outbound.raw_os_error(),
            "WebSocket connection failed",
        );
    }
    mapped
}

fn wait_for_connect<F, T, E>(
    runtime: &tokio::runtime::Handle,
    abort: &mut impl TurnAbort,
    timeout: Duration,
    connect: F,
) -> Result<T, ConnectWaitError<E>>
where
    F: Future<Output = Result<T, E>>,
{
    if abort.is_aborted() {
        return Err(ConnectWaitError::Canceled);
    }
    let canceled = Arc::new(Notify::new());
    let wake_canceled = Arc::clone(&canceled);
    let _abort_waker = abort.register_waker(Arc::new(move || wake_canceled.notify_one()));
    let result = runtime.block_on(async {
        // A wake only asks us to recheck the source. Keep the same upgrade
        // and deadline, polling them first so stale hints cannot starve either.
        let timed_connect = tokio::time::timeout(timeout, connect);
        tokio::pin!(timed_connect);
        loop {
            if abort.is_aborted() {
                break Err(ConnectWaitError::Canceled);
            }
            tokio::select! {
                biased;
                result = &mut timed_connect => break match result {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(error)) => Err(ConnectWaitError::Connect(error)),
                    Err(_) => Err(ConnectWaitError::Timeout),
                },
                () = canceled.notified() => continue,
            }
        }
    });
    if abort.is_aborted() {
        Err(ConnectWaitError::Canceled)
    } else {
        result
    }
}

/// Serializes one Responses envelope and hands it to the writer only while the
/// turn still owns cancellation authority.
fn serialize_and_enqueue_envelope(
    envelope: &impl serde::Serialize,
    abort: &mut impl TurnAbort,
    on_dispatched: &mut impl FnMut(Instant),
    enqueue: impl FnOnce(String) -> Result<(), LlmError>,
) -> Result<(), LlmError> {
    serialize_and_enqueue_envelope_observed(envelope, abort, on_dispatched, &mut None, enqueue)
}

/// Conservative decimal 16 MB admission limit for the actual selected envelope.
/// This is local policy, not an inferred universal server or token limit.
const MAX_ENCODED_REQUEST_BYTES: usize = 16_000_000;

/// Measure only the selected frame, after chaining but before capture or VCR
/// matching. Omit all typed media together on overflow, leaving opaque replay
/// intact. The final serializer
/// still owns admission if the text and omission markers alone are too large.
fn omit_oversized_media(envelope: &mut super::WsResponseCreate) -> Result<(), LlmError> {
    use super::ResponsesInputItem::MediaOutput;

    if !envelope
        .body
        .input
        .iter()
        .any(|item| matches!(item, MediaOutput(_)))
    {
        return Ok(());
    }
    let mut encoded_len = 0;
    serde_json::to_writer(
        super::ByteCountWriter {
            encoded_len: &mut encoded_len,
        },
        &*envelope,
    )
    .map_err(LlmError::Json)?;
    if encoded_len <= MAX_ENCODED_REQUEST_BYTES as u64 {
        return Ok(());
    }

    for item in &mut envelope.body.input {
        let MediaOutput(output) = item else { continue };
        for part in output["output"].as_array_mut().expect("typed media output") {
            if let Some(text) = super::media_omission_text(part) {
                *part = serde_json::json!({
                    "type": "input_text",
                    "text": text,
                });
            }
        }
    }
    Ok(())
}

/// Observed serializer/enqueue path used only by the private stage trace.
fn serialize_and_enqueue_envelope_observed(
    envelope: &impl serde::Serialize,
    abort: &mut impl TurnAbort,
    on_dispatched: &mut impl FnMut(Instant),
    private_trace: &mut Option<private_trace::AttemptTrace>,
    enqueue: impl FnOnce(String) -> Result<(), LlmError>,
) -> Result<(), LlmError> {
    if abort.is_aborted() {
        return Err(LlmError::Canceled);
    }
    let serialization_started = private_trace::started(private_trace);
    let text = serde_json::to_string(envelope).map_err(LlmError::Json)?;
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), serialization_started) {
        trace.serialization_finished(started, text.len());
    }
    if abort.is_aborted() {
        return Err(LlmError::Canceled);
    }
    if text.len() > MAX_ENCODED_REQUEST_BYTES {
        return Err(LlmError::EncodedMessageTooLarge {
            bytes: text.len(),
            limit: MAX_ENCODED_REQUEST_BYTES,
        });
    }
    on_dispatched(Instant::now());
    if abort.is_aborted() {
        return Err(LlmError::Canceled);
    }
    if let Some(trace) = private_trace.as_mut() {
        trace.record_dispatch();
    }
    let enqueue_started = private_trace::started(private_trace);
    let result = enqueue(text);
    if let (Some(trace), Some(started)) = (private_trace.as_mut(), enqueue_started) {
        trace.enqueue_finished(started);
    }
    result
}

impl Drop for WsConn {
    fn drop(&mut self) {
        // Stops the two background tasks at the next await point —
        // the runtime then closes the underlying socket as a side
        // effect of dropping its owned `WebSocketStream` halves.
        self.reader_abort.abort();
        self.writer_abort.abort();
    }
}

pub(super) fn run_vcr_replay_turn(
    vcr_config: &tau_vcr::VcrConfig,
    config: &ResponsesConfig,
    agent_prompt_id: &str,
    request: &PromptPayload<'_>,
    response_mode: ResponseMode,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<Option<StreamState>, LlmError> {
    // VCR has no live socket proof. Try the only two historical live shapes:
    // causal mismatch/fresh socket sent full context, while a compatible warm
    // socket sent a transcript-derived chained delta.
    let full = build_replay_request_body(config, request, None)?;
    let replay_anchor = CachedResponseAnchor::latest_from_context(request);
    let chained = build_replay_request_body(config, request, replay_anchor.as_ref())?;
    let request_bodies = if chained == full {
        vec![full]
    } else {
        vec![full, chained]
    };
    let Some(cassette) = load_provider_stream_cassette_candidates(
        vcr_config,
        request,
        agent_prompt_id,
        tau_proto::ProviderBackendTransport::Websocket,
        &request_bodies,
    )?
    else {
        return Ok(None);
    };
    run_replay(&cassette.stream, response_mode, on_update).map(Some)
}

fn build_replay_request_body(
    config: &ResponsesConfig,
    request: &PromptPayload<'_>,
    anchor: Option<&CachedResponseAnchor>,
) -> Result<serde_json::Value, LlmError> {
    super::require_resolved_images(config, request.context)?;
    let mut envelope = build_ws_envelope(config, request, anchor, None);
    omit_oversized_media(&mut envelope)?;
    let mut request_body = serde_json::to_value(&envelope).map_err(LlmError::Json)?;
    super::redact_image_data_urls(&mut request_body);
    Ok(request_body)
}
pub(super) fn run_replay(
    stream: &ProviderRawEventStream,
    response_mode: ResponseMode,
    on_update: &mut impl FnMut(&StreamState),
) -> Result<StreamState, LlmError> {
    let mut state = StreamState::new();
    let mut reasoning_item_run =
        (response_mode == ResponseMode::Ordinary).then(ReasoningItemRun::default);
    let mut compact_shape =
        (response_mode == ResponseMode::Compact).then(CompactStreamShape::default);
    for (index, event) in stream.raw_events.iter().enumerate() {
        let decoded =
            DecodedEvent::decode(&event.raw).map_err(|_| malformed_text_error(event.raw.len()))?;
        if let Some(shape) = compact_shape.as_mut() {
            shape.validate(decoded.value())?;
            state.compact_progress_updates = shape.progress_updates;
            on_update(&state);
            if shape.is_ignored_notification(decoded.value()) {
                continue;
            }
        }
        if response_mode == ResponseMode::LocalSummary {
            crate::local_compaction::validate_event(decoded.value())?;
            if crate::local_compaction::ignore_event(decoded.value(), &mut state) {
                continue;
            }
        }
        let terminal = apply_ws_replay_decoded_event(&mut state, &decoded, on_update)?;
        if let Some(run) = reasoning_item_run.as_mut() {
            run.observe(&state, decoded.value())?;
        }
        if terminal {
            if index + 1 != stream.raw_events.len() {
                return Err(super::replay_unconsumed_frames_error(
                    tau_proto::ProviderBackendTransport::Websocket,
                    stream.raw_events.len() - index - 1,
                ));
            }
            return Ok(state);
        }
    }
    let now = path_std_time::Instant::now();
    Err(super::stream_ended_without_terminal_error(
        tau_proto::ProviderBackendTransport::Websocket,
        "vcr-replay",
        now,
        now,
        &state,
    ))
}

/// Build the client `Request` for the WS upgrade — URL + bearer +
/// Codex-specific headers.
fn build_request(config: &ResponsesConfig, thread_id: &str) -> Result<Request, LlmError> {
    let url = build_ws_url(&config.base_url)?;
    let mut request: Request = url
        .as_str()
        .into_client_request()
        .map_err(|error| LlmError::ReloadableConfig(format!("WebSocket request: {error}")))?;
    if config.forwarded_socket.is_none() {
        set_header(
            request.headers_mut(),
            "Authorization",
            &format!("Bearer {}", config.api_key),
        )?;
    }
    set_header(request.headers_mut(), "OpenAI-Beta", OPENAI_BETA_WS)?;
    set_header(request.headers_mut(), "session-id", thread_id)?;
    set_header(request.headers_mut(), "thread-id", thread_id)?;
    if config.forwarded_socket.is_none()
        && let Some(account_id) = config.account_id.as_deref()
    {
        set_header(request.headers_mut(), "chatgpt-account-id", account_id)?;
    }
    Ok(request)
}

/// Reader task. Pumps server frames into the inbound channel until
/// the stream ends, the channel receiver is dropped (WsConn went
/// away), or the task is aborted on Drop. Auto-pongs are handled
/// transparently inside `tungstenite`'s state machine — they're
/// buffered on the sink half and flushed by the writer task's next
/// send (the periodic ping in the steady state).
async fn read_loop(
    mut stream: Stream,
    tx: InboundSender,
    connection_epoch: Option<u64>,
    timing: Arc<message_read_timing::MessageReadTiming>,
) {
    while let Some(item) = stream.next().await {
        let (event, terminal) = match item {
            Ok(Message::Text(text)) => {
                let read = timing.observe();
                timing.reported.observe(text.as_str());
                (InboundEvent::Event { text, read }, false)
            }
            Ok(Message::Close(frame)) => {
                tracing::info!(
                    target: crate::LOG_TARGET,
                    connection_epoch,
                    owner = "reader",
                    reason = "close_frame",
                    "ws server closed connection; it will be reopened on the next turn",
                );
                (
                    InboundEvent::Closed {
                        termination: path_crate_attempt_failure::WsTermination::CloseFrame {
                            code: frame.as_ref().map(|frame| u16::from(frame.code)),
                            reason: frame
                                .as_ref()
                                .map(|frame| frame.reason.to_string())
                                .filter(|reason| !reason.is_empty()),
                        },
                    },
                    true,
                )
            }
            Ok(Message::Binary(bytes)) => (
                InboundEvent::FrameFailure(path_crate_attempt_failure::FrameFailure::new(
                    path_crate_attempt_failure::FrameFailureKind::Binary,
                    bytes.len(),
                )),
                true,
            ),
            Ok(Message::Ping(_)) => {
                timing.observe_control(true);
                continue;
            }
            Ok(Message::Pong(_)) => {
                timing.observe_control(false);
                continue;
            }
            Ok(Message::Frame(_)) => {
                // Tungstenite does not surface raw frames on this stream.
                continue;
            }
            Err(tungstenite::Error::Capacity(_)) => (InboundEvent::ResourceLimit, true),
            Err(e) => {
                tracing::warn!(
                    target: crate::LOG_TARGET,
                    connection_epoch,
                    owner = "reader",
                    reason = "read_failure",
                    "ws read failed — connection will be reopened on next turn",
                );
                let _ = e;
                (
                    InboundEvent::Error {
                        kind: path_crate_attempt_failure::TransportFailureKind::Read,
                    },
                    true,
                )
            }
        };
        if tx.send(event).await.is_err() {
            // Receiver dropped — WsConn went away mid-stream. We're
            // done.
            return;
        }
        if terminal {
            return;
        }
    }
    // Stream ended without a close frame (clean EOF). Surface it as
    // a `Closed` so the next `run_turn` call returns a retryable
    // error rather than parking until the idle deadline.
    let _ = tx
        .send(InboundEvent::Closed {
            termination: path_crate_attempt_failure::WsTermination::CleanEof,
        })
        .await;
}

/// Writer task. Drains outbound commands and emits periodic client
/// WebSocket control pings to keep the upstream's keepalive timer happy. These
/// frames are transport-only and never carry a Responses request. Exits when
/// the command channel is closed (WsConn was dropped) or when the
/// sink errors (server hung up mid-write); on the latter, signals
/// the failure through the independent control state so a sync `run_turn`
/// wakes immediately rather than waiting on the
/// reader to independently notice the close (which it might miss
/// entirely on a half-open socket).
async fn write_loop<S>(
    mut sink: S,
    mut rx: UnboundedReceiver<WsCommand>,
    inbound_control: Arc<InboundControl>,
    ping_interval: Duration,
    connection_epoch: Option<u64>,
    harness_protocol: Option<tau_proto::ProtocolVersion>,
    mut submit: impl FnMut(ProviderDebugCapture),
) where
    S: FuturesSink<Message> + Unpin,
{
    let mut ticker = tokio::time::interval(ping_interval);
    // First tick fires immediately by default — skip it. Pinging
    // right after a freshly-completed upgrade burns RTT for no
    // benefit; the upstream's timer just reset.
    ticker.set_missed_tick_behavior(path_tokio_time::MissedTickBehavior::Skip);
    ticker.tick().await;
    let mut request_difference = RequestDifference::new(harness_protocol);
    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                Some(WsCommand::SendText(text, identity)) => {
                    if request_difference.send(&mut sink, text, identity, &mut submit).await.is_err() {
                        tracing::warn!(
                            target: crate::LOG_TARGET,
                            connection_epoch,
                            owner = "writer",
                            reason = "request_send_failure",
                            "ws write failed — waking active turn owner",
                        );
                        inbound_control.notify_writer_failure(
                            path_crate_attempt_failure::TransportFailureKind::Send,
                        );
                        return;
                    }
                }
                // Command channel closed — WsConn was dropped.
                // Close the sink gracefully so the server gets a
                // proper close frame instead of a torn TCP socket.
                // No `inbound_tx` signal: the receiver was dropped
                // alongside the sender (both live on `WsConn`).
                None => {
                    let _ = sink.close().await;
                    return;
                }
            },
            _ = ticker.tick() => {
                match sink.send(Message::Ping(Vec::new().into())).await {
                    Ok(()) => {}
                    Err(_) => {
                        tracing::warn!(
                            target: crate::LOG_TARGET,
                            connection_epoch,
                            owner = "writer",
                            reason = "control_ping_failure",
                            "websocket_control_ping failed — waking active turn owner",
                        );
                        inbound_control.notify_writer_failure(
                            path_crate_attempt_failure::TransportFailureKind::WebSocketControlPing,
                        );
                        return;
                    }
                }
            }
        }
    }
}

/// Map the configured HTTP base URL to a `ws://` / `wss://` URL
/// pointing at the Codex Responses endpoint.
fn build_ws_url(base_url: &str) -> Result<String, LlmError> {
    let base = base_url.trim_end_matches('/');
    let rest = if let Some(rest) = base.strip_prefix("https://") {
        return Ok(format!("wss://{rest}/codex/responses"));
    } else if let Some(rest) = base.strip_prefix("http://") {
        rest
    } else {
        return Err(LlmError::ReloadableConfig(format!(
            "WebSocket scheme unsupported in base_url: {base_url}"
        )));
    };
    Ok(format!("ws://{rest}/codex/responses"))
}

fn set_header(
    headers: &mut tungstenite::http::HeaderMap,
    name: &'static str,
    value: &str,
) -> Result<(), LlmError> {
    let header_value = value
        .parse()
        .map_err(|error| LlmError::ReloadableConfig(format!("WebSocket header {name}: {error}")))?;
    headers.insert(name, header_value);
    Ok(())
}

fn upgrade_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            tau_provider::retry_policy::parse_retry_after(value, path_std_time::SystemTime::now())
        })
}

fn map_ws_connect_error(e: tungstenite::Error) -> LlmError {
    if let tungstenite::Error::Http(response) = &e {
        let code = response.status().as_u16();
        if code == 426 {
            return LlmError::WsUpgradeRequired;
        }
        let body = response
            .body()
            .as_ref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(str::to_owned)
            .unwrap_or_default();
        let retry_after = upgrade_retry_after(response.headers());
        let request_id = ["x-request-id", "request-id", "openai-request-id"]
            .into_iter()
            .find_map(|name| response.headers().get(name))
            .and_then(|value| value.to_str().ok());
        return match retry_after {
            Some(delay) => LlmError::HttpStatusRetryAfter(code, body, delay),
            None => LlmError::HttpStatus(code, body),
        }
        .observed(path_crate_attempt_failure::AttemptFailureEvidence::upgrade(
            request_id,
            path_crate_attempt_failure::TransportFailureKind::Upgrade,
        ));
    }
    if let tungstenite::Error::Io(error) = &e
        && let Some(outbound) = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<tau_provider::OutboundError>())
    {
        return LlmError::Outbound(outbound.clone()).observed(
            path_crate_attempt_failure::AttemptFailureEvidence::transport(
                path_crate_attempt_failure::TransportPhase::PreUpgrade,
                false,
                path_crate_attempt_failure::TransportFailureKind::Outbound,
            ),
        );
    }
    // Network / TLS / protocol — treat as retryable transport.
    let _ = e;
    LlmError::HttpStatus(0, "stream error: websocket connection failed".to_owned()).observed(
        path_crate_attempt_failure::AttemptFailureEvidence::transport(
            path_crate_attempt_failure::TransportPhase::PreUpgrade,
            false,
            path_crate_attempt_failure::TransportFailureKind::Upgrade,
        ),
    )
}

#[cfg(test)]
mod tests;
