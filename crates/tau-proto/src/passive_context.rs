//! Generic extension-owned transcript appends, passive unless explicitly
//! activated.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::{AgentId, ExtensionName, SessionId};

/// Maximum UTF-8 body size accepted by the passive append API.
pub const PASSIVE_CONTEXT_BODY_LIMIT: usize = 64 * 1024;

/// A configured extension's typed description of passive ToolData.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassiveContextKind {
    /// Unclassified output from a configured extension.
    #[default]
    ExtensionOutput,
    /// Output from a user-run command, not an agent tool call.
    UserCommandOutput,
    /// A previously held directory update lock is no longer valid.
    DirectoryLockLost,
}

impl PassiveContextKind {
    /// Select this kind's shared output family.
    pub const fn family(self) -> crate::RegisteredPayloadEnvelope {
        match self {
            Self::ExtensionOutput => crate::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE,
            Self::UserCommandOutput => crate::USER_COMMAND_OUTPUT_PAYLOAD_ENVELOPE,
            Self::DirectoryLockLost => crate::DIRECTORY_LOCK_LOST_PAYLOAD_ENVELOPE,
        }
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Request to append attributed output, optionally waking the recipient.
///
/// The configured publisher owns operation IDs within each agent. Retrying the
/// same ID, body and activation choice is idempotent, including after harness
/// restart; reusing it with different content fails. This facility never
/// executes the operation that produced the output.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtPassiveContextAppendRequest {
    /// Descriptive provenance claimed by the configured producer.
    #[serde(default, skip_serializing_if = "PassiveContextKind::is_default")]
    pub kind: PassiveContextKind,
    /// Explicitly request a turn when this new output commits.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inference_activation: bool,
    /// Bound harness session expected by the caller.
    pub session_id: SessionId,
    /// Loaded transcript receiving the output.
    pub agent_id: AgentId,
    /// Nonempty publisher-scoped identifier, at most 256 UTF-8 bytes.
    pub operation_id: String,
    /// Untrusted output body, bounded by [`PASSIVE_CONTEXT_BODY_LIMIT`].
    pub body: String,
}

/// Canonical, attributed extension output accepted into an agent journal.
///
/// The harness stamps publisher identity and renders the shared output
/// envelope. Only an explicitly activating fact creates a wake obligation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPassiveContextAppended {
    /// Admitted presentation kind, independent of operation identity.
    #[serde(default, skip_serializing_if = "PassiveContextKind::is_default")]
    pub kind: PassiveContextKind,
    /// Whether this occurrence owes an inference. Historical appends are
    /// passive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inference_activation: bool,
    /// Session that admitted the append.
    pub session_id: SessionId,
    /// Transcript receiving the output.
    pub agent_id: AgentId,
    /// Authenticated configured extension, not a payload-local claim.
    pub publisher: ExtensionName,
    /// Idempotency key within this publisher and agent.
    pub operation_id: String,
    /// Complete generic output frame, retained for older journal readers.
    pub text: String,
    /// Identity of producer bytes, absent on historical rendered-text facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_identity: Option<PassiveBodyIdentity>,
}

/// Fingerprint of the original body, including its exact trailing whitespace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PassiveBodyIdentity {
    /// BLAKE3 of the producer's UTF-8 bytes.
    raw: [u8; 32],
    /// Older journals retain only escaped bytes. Usually their digest is `raw`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    escaped: Option<[u8; 32]>,
}

impl PassiveBodyIdentity {
    /// Capture identity before formatting makes distinct bodies look alike.
    pub fn new(body: &str) -> Self {
        let raw = *blake3::hash(body.as_bytes()).as_bytes();
        let escaped = match crate::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE.escape_body(body) {
            Cow::Borrowed(_) => None,
            Cow::Owned(text) => Some(*blake3::hash(text.as_bytes()).as_bytes()),
        };
        Self { raw, escaped }
    }
}

/// Replay-derived comparison scheme of the original committed operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PassiveOperationIdentity {
    /// New records compare the producer bytes, before escaping or framing.
    Raw([u8; 32]),
    /// Historical frames identify the escaped, but unpadded, body.
    Escaped([u8; 32]),
    /// Other historical shapes retain their exact text identity.
    Frame([u8; 32]),
}

impl AgentPassiveContextAppended {
    /// Project this fact into context without altering the stable journal
    /// frame.
    pub fn context_text_at(&self, time: crate::UnixMicros) -> String {
        use crate::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE as GENERIC;
        if !GENERIC.matches_whole(&self.text) {
            return crate::TAU_EXTENSION_OUTPUT_PAYLOAD_ENVELOPE.with_time(self.text.clone(), time);
        }
        if self.kind == PassiveContextKind::ExtensionOutput {
            return GENERIC.with_time(self.text.clone(), time);
        }
        // The immutable generic frame has already escaped its own exact close.
        // Keep those visible bytes and let the specific family escape its
        // close.
        let body = if self.text.ends_with("/>") {
            Some("")
        } else {
            self.text
                .split_once(">\n")
                .and_then(|(_, body)| body.strip_suffix(GENERIC.exact_close))
        };
        let Some(body) = body else {
            return GENERIC.with_time(self.text.clone(), time);
        };
        let family = self.kind.family();
        let frame = family
            .render_attributed(&[("publisher", self.publisher.to_string())], body)
            .expect("registered publisher");
        family.with_time(frame, time)
    }

    /// Index only the evidence available on the immutable original fact.
    pub fn operation_identity(&self) -> PassiveOperationIdentity {
        if let Some(identity) = &self.body_identity {
            PassiveOperationIdentity::Raw(identity.raw)
        } else if let Some(body) = self.historical_escaped_body() {
            PassiveOperationIdentity::Escaped(*blake3::hash(body.as_bytes()).as_bytes())
        } else {
            PassiveOperationIdentity::Frame(*blake3::hash(self.text.as_bytes()).as_bytes())
        }
    }

    /// Compare a retry using the scheme of the committed fact.
    pub fn matches_identity(&self, committed: &PassiveOperationIdentity) -> bool {
        if let (Some(identity), PassiveOperationIdentity::Escaped(hash)) =
            (&self.body_identity, committed)
        {
            return identity.escaped.as_ref().unwrap_or(&identity.raw) == hash;
        }
        &self.operation_identity() == committed
    }

    /// The two historical `extension_output` serializers were reversible up to
    /// exact-close escaping. Match the exact opening for this publisher and ID;
    /// never interpret attribute lookalikes or trim producer bytes.
    fn historical_escaped_body(&self) -> Option<&str> {
        use crate::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE as FAMILY;
        const WITH_ID: crate::RegisteredPayloadEnvelope = crate::RegisteredPayloadEnvelope {
            ordered_attributes: &["publisher", "operation_id"],
            ..FAMILY
        };
        let publisher = ("publisher", self.publisher.to_string());
        let (opening, rest) = self.text.split_once('>')?;
        let with_id = opening.contains(" operation_id=\"");
        let empty = if with_id {
            WITH_ID.render_attributed(
                &[publisher, ("operation_id", self.operation_id.clone())],
                "",
            )
        } else {
            FAMILY.render_attributed(&[publisher], "")
        }
        .expect("registered historical passive attributes");
        if self.text == empty {
            return Some("");
        }
        let body = rest.strip_suffix(FAMILY.exact_close)?;
        if Some(opening) != empty.strip_suffix("/>") || body.contains(FAMILY.exact_close) {
            return None;
        }
        if with_id {
            Some(body)
        } else {
            body.strip_prefix('\n')?.strip_suffix('\n')
        }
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
