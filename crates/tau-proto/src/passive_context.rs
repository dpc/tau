//! Generic extension-owned, non-activating transcript appends.

use serde::{Deserialize, Serialize};

use crate::{AgentId, ExtensionName, SessionId};

/// Maximum UTF-8 body size accepted by the passive append API.
pub const PASSIVE_CONTEXT_BODY_LIMIT: usize = 64 * 1024;

/// Request to append attributed output without scheduling inference.
///
/// The configured publisher owns operation IDs within each agent. Retrying the
/// same ID and body is idempotent, including after harness restart; reusing it
/// with different content fails. This facility never executes the operation
/// that produced the output.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtPassiveContextAppendRequest {
    /// Bound harness session expected by the caller.
    pub session_id: SessionId,
    /// Loaded transcript receiving the output.
    pub agent_id: AgentId,
    /// Nonempty publisher-scoped identifier, at most 256 UTF-8 bytes.
    pub operation_id: String,
    /// Untrusted output body, bounded by [`PASSIVE_CONTEXT_BODY_LIMIT`].
    pub body: String,
}

/// Canonical, attributed passive output accepted into an agent journal.
///
/// The harness stamps publisher identity and renders the shared output
/// envelope. This fact never creates an inference activation obligation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPassiveContextAppended {
    /// Session that admitted the append.
    pub session_id: SessionId,
    /// Transcript receiving the output.
    pub agent_id: AgentId,
    /// Authenticated configured extension, not a payload-local claim.
    pub publisher: ExtensionName,
    /// Idempotency key within this publisher and agent.
    pub operation_id: String,
    /// Complete registered output envelope.
    pub text: String,
}

impl AgentPassiveContextAppended {
    /// Compare retries across the presentation change that removed the
    /// operation ID from the frame. Only normalize the old canonical opening
    /// for this exact publisher and ID. The journal and its transcript remain
    /// untouched.
    pub fn comparison_text(&self) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;

        use crate::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE as CURRENT;

        let Some((opening, rest)) = self.text.split_once('>') else {
            return Cow::Borrowed(&self.text);
        };
        if !opening.contains(" operation_id=\"") {
            return Cow::Borrowed(&self.text);
        }
        const OLD: crate::RegisteredPayloadEnvelope = crate::RegisteredPayloadEnvelope {
            ordered_attributes: &["publisher", "operation_id"],
            ..CURRENT
        };
        let publisher = ("publisher", self.publisher.to_string());
        let empty = OLD
            .render_attributed(
                &[
                    publisher.clone(),
                    ("operation_id", self.operation_id.clone()),
                ],
                "",
            )
            .expect("historical passive attributes are registered");
        let body = if self.text == empty {
            ""
        } else if Some(opening) == empty.strip_suffix("/>")
            && let Some(body) = rest.strip_suffix(OLD.exact_close)
            && !body.contains(OLD.exact_close)
        {
            body
        } else {
            return Cow::Borrowed(&self.text);
        };
        Cow::Owned(
            CURRENT
                .render_attributed(&[publisher], body)
                .expect("registered passive publisher"),
        )
    }
}

/// Outcome of one passive append attempt, not of the external operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PassiveContextAppendOutcome {
    /// The fact committed, or an identical operation had already committed.
    Committed,
    /// No new fact was committed by this attempt.
    Failed {
        /// Bounded diagnostic explaining admission or publication failure.
        reason: String,
    },
}

/// Transient harness result, correlated without interpreting extension
/// payloads.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtPassiveContextAppendResult {
    /// Requested session.
    pub session_id: SessionId,
    /// Requested transcript.
    pub agent_id: AgentId,
    /// Configured publisher whose operation was attempted.
    pub publisher: ExtensionName,
    /// Operation identifier from the request.
    pub operation_id: String,
    /// Commit or failure result. Silence is an unconfirmed outcome, not
    /// failure.
    pub outcome: PassiveContextAppendOutcome,
}
