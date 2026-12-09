//! Private first-byte differences between consecutive sends on one socket.

use std::sync::OnceLock;

use futures_util::Sink;
use futures_util::sink::SinkExt as _;
use serde::Serialize;
use tau_proto::{AgentPromptId, ProtocolVersion, SessionId};
use tau_provider::debug_capture_writer::{ProviderDebugCapture, ProviderDebugCaptureClass};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use crate::attempt_failure::DispatchCorrelation;

/// Process-wide budget for outgoing text retained beyond the send.
static BASELINE_BYTES: Semaphore = Semaphore::const_new(64 * 1024 * 1024);

/// Configure from the single supervising harness connection in this process.
static HARNESS_PROTOCOL: OnceLock<Option<ProtocolVersion>> = OnceLock::new();

/// Install the protocol revision advertised by the supervising harness.
pub fn configure_request_difference_capture(version: Option<ProtocolVersion>) {
    let _ = HARNESS_PROTOCOL.set(version);
}

/// Return the startup revision for the WebSocket writer.
pub(super) fn harness_protocol() -> Option<ProtocolVersion> {
    HARNESS_PROTOCOL.get().copied().flatten()
}

/// Prompt-backed attribution for one selected wire send.
pub(super) struct RequestIdentity {
    /// Session scope of the private diagnostic.
    session_id: SessionId,
    /// Existing request-capture correlation.
    request_id: RequestId,
}

impl RequestIdentity {
    /// Select only requests eligible for private provider capture.
    pub(super) fn selected(
        enabled: bool,
        session_id: &SessionId,
        agent_prompt_id: &str,
        correlation: Option<&DispatchCorrelation>,
    ) -> Option<Self> {
        if !enabled {
            return None;
        }
        Some(Self {
            session_id: session_id.clone(),
            request_id: RequestId {
                agent_prompt_id: AgentPromptId::parse(agent_prompt_id).ok()?,
                logical_attempt: correlation.map(DispatchCorrelation::logical_attempt),
                wire_dispatch_index: correlation.map(DispatchCorrelation::wire_dispatch_index),
            },
        })
    }
}

/// Identifies the dispatched request without needing a later provider response.
#[derive(Serialize)]
struct RequestId {
    /// Harness request identity, also used in the private capture filename.
    agent_prompt_id: AgentPromptId,
    /// One-based logical attempt, when assigned.
    logical_attempt: Option<u64>,
    /// One-based dispatch within that attempt, when assigned.
    wire_dispatch_index: Option<u64>,
}

/// Socket-local preceding send. Dropping it releases its share of the budget.
struct Baseline {
    /// Private request attribution.
    identity: RequestIdentity,
    /// The actual UTF-8 application bytes passed to the sink.
    text: Utf8Bytes,
    /// Shared process budget charged at the original allocation capacity.
    _permit: SemaphorePermit<'static>,
}

/// Best-effort observer owned by one WebSocket writer.
pub(super) struct RequestDifference {
    /// The harness can accept this capture class without a decode error.
    supported: bool,
    /// At most the immediately preceding eligible send.
    previous: Option<Baseline>,
}

impl RequestDifference {
    /// Select capture only for a harness that understands the sidecar class.
    pub(super) fn new(harness_protocol: Option<ProtocolVersion>) -> Self {
        Self {
            supported: harness_protocol
                .is_some_and(ProtocolVersion::supports_websocket_request_difference),
            previous: None,
        }
    }

    /// Send the original text, then compare and submit only on successful
    /// flush.
    pub(super) async fn send<S: Sink<Message> + Unpin>(
        &mut self,
        sink: &mut S,
        text: String,
        identity: Option<RequestIdentity>,
        submit: &mut impl FnMut(ProviderDebugCapture),
    ) -> Result<(), S::Error> {
        let Some(identity) = identity.filter(|_| self.supported) else {
            self.previous = None;
            return sink.send(Message::Text(text.into())).await;
        };
        let capacity = text.capacity();
        let text = Utf8Bytes::from(text);
        sink.send(Message::Text(text.clone())).await?;
        self.observe(identity, text, capacity, submit);
        Ok(())
    }

    /// Compare within one session and replace the baseline if budget permits.
    fn observe(
        &mut self,
        identity: RequestIdentity,
        text: Utf8Bytes,
        capacity: usize,
        submit: &mut impl FnMut(ProviderDebugCapture),
    ) {
        if let Some(previous) = self.previous.take()
            && previous.identity.session_id == identity.session_id
            && let Some(capture) = capture_difference(&previous, &identity, text.as_bytes())
        {
            submit(capture);
        }
        if let Ok(capacity) = u32::try_from(capacity)
            && let Ok(permit) = BASELINE_BYTES.try_acquire_many(capacity)
        {
            self.previous = Some(Baseline {
                identity,
                text,
                _permit: permit,
            });
        }
    }
}

/// Find the first differing byte (or end of the shorter text) and keep at most
/// three bytes per side. Equal messages produce no record.
fn capture_difference(
    previous: &Baseline,
    current: &RequestIdentity,
    current_text: &[u8],
) -> Option<ProviderDebugCapture> {
    let previous_text = previous.text.as_bytes();
    let offset = previous_text
        .iter()
        .zip(current_text)
        .position(|(previous, current)| previous != current)
        .or_else(|| {
            (previous_text.len() != current_text.len())
                .then(|| previous_text.len().min(current_text.len()))
        })?;
    let record = serde_json::json!({
        "previous_request_id": previous.identity.request_id,
        "current_request_id": current.request_id,
        "first_different_byte_offset": offset,
        "previous_hex": hex_sample(&previous_text[offset..]),
        "current_hex": hex_sample(&current_text[offset..]),
    });
    Some(ProviderDebugCapture::new(
        current.session_id.clone(),
        current.request_id.agent_prompt_id.clone(),
        ProviderDebugCaptureClass::WebsocketRequestDifference,
        serde_json::to_vec(&record).ok()?,
    ))
}

/// Encode at most three raw bytes, or `""` if this side ended at the offset.
fn hex_sample(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take(3)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
