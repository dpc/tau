//! Ephemeral outbound dispatch for an opted-in configured message bridge.

use serde::{Deserialize, Serialize};

use super::{RouteEndpoint, RouteResource};
use crate::{BlobReference, ObservationId, SessionId, ToolCallId, ToolName};

/// A bridge-resolved native operation. The model cannot supply its backing
/// grant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouteAction {
    /// Public operation name (`message` for ordinary sends).
    pub name: String,
    /// Actual registered native tool whose existing role grant this operation
    /// requires.
    pub backing: ToolName,
    /// Closed object schema using the ordinary Tau tool validator's supported
    /// subset. Enforce native constraints again before reading or sending.
    pub options: serde_json::Value,
    /// Native attachment semantics; no modes means text only.
    pub modes: Vec<AttachmentMode>,
    /// Whether a nonempty attachment list can be sent without text.
    pub attachments_only: bool,
}

/// A volatile address. A native bridge must opt in to every supported
/// operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutboundDestination {
    /// Current bridge-authenticated locator, scope, and ordinary owner.
    pub resource: RouteResource,
    /// Opaque native lookup key, not authority. New incarnations get fresh
    /// keys.
    pub key: ObservationId,
    /// Restrict a native reply to its original recipient and assignment
    /// generation.
    pub reply: Option<ReplyOwner>,
    /// Let local workers address this proactive message offer by locator and
    /// request its assignment. Private offers and native replies keep this
    /// false.
    #[serde(default)]
    pub requestable: bool,
    /// Only resource-scoped native actions belong here.
    pub actions: Vec<RouteAction>,
}

/// Immutable native reply ownership; copying the address cannot transfer it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReplyOwner {
    /// Agent selected at original delivery.
    pub actor: RouteEndpoint,
    /// Delegation at original delivery (or none for ordinary delivery).
    pub assignment: Option<ObservationId>,
}

/// Explicit distinction between disclosing a store reference and uploading
/// original bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentMode {
    /// Disclose the reference only, with no store I/O.
    Reference,
    /// Read and upload the original through the adapter's native upload
    /// pipeline.
    Upload,
}

/// A single original byte object and optional native presentation hints.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAttachment {
    /// Only a Tau blob can select file content.
    pub blob: BlobReference,
    /// Basename hint, never a path to open.
    pub filename: Option<String>,
    /// Declaration subject to the native adapter's content policy.
    pub content_type: Option<String>,
}

/// One actual worker's checked arguments for a particular native operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutboundArguments {
    /// Operation name selected from the destination descriptor.
    pub operation: String,
    /// Text for `message`.
    pub message: Option<String>,
    /// Blob-only attachments; validated together before the first read.
    pub attachments: Vec<RouteAttachment>,
    /// Required exactly when there are attachments.
    pub attachment_mode: Option<AttachmentMode>,
    /// Validated against the selected native schema.
    pub options: serde_json::Value,
}

/// One private, directed attempt. Never logged, replayed, or retried by the
/// harness.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutboundInvoke {
    /// Exact live session.
    pub session_id: SessionId,
    /// Existing agent tool call correlation.
    pub call_id: ToolCallId,
    /// Fresh nonce distinguishing this dispatch from call ID or selector reuse.
    pub attempt: ObservationId,
    /// Destination incarnation supplied by the native bridge.
    pub destination: ObservationId,
    /// Actual caller for every native action, report, and terminal.
    pub actor: RouteEndpoint,
    /// Source of native authority, separate from the actor.
    pub authority: RouteEndpoint,
    /// Exact delegation, absent for ordinary independent grants.
    pub assignment: Option<ObservationId>,
    /// Operation arguments with no identity or authorization overrides.
    pub arguments: OutboundArguments,
}

/// Result of native work, preserving uncertainty and partial external effects.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum OutboundReceipt {
    /// Native success, with the bridge's existing result or receipt.
    Confirmed(serde_json::Value),
    /// Pre-effect rejection, positively known to have made no external write.
    NotStarted(String),
    /// A definite negative native reply after a request was transmitted.
    /// Preserve its reason and attempt metadata without claiming a send.
    Refused(serde_json::Value),
    /// Some native work completed but the whole operation did not.
    Partial(String),
    /// The bridge cannot establish whether the native operation completed.
    Unknown(String),
}
/// Additional private requests gated on the outbound protocol revision.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum OutboundRequest {
    /// Publish an ephemeral native address. The bridge revalidates the binding
    /// and all native grants on every use.
    Offer {
        destination: Box<OutboundDestination>,
    },
    /// Retire exactly this address even if its printable alias has been reused.
    Retire { destination: ObservationId },
    /// Request the admission cut for a native effect or blob read. Revalidate
    /// *each* new effect; only work already admitted may finish after revoke.
    Admit { attempt: ObservationId },
    /// Admit a more-specific native subject resolved under the offered lane.
    /// Use this for operations on addressed descendants; an overridden child
    /// must not inherit the parent's older grant.
    AdmitSubject {
        /// Original live attempt.
        attempt: ObservationId,
        /// Native scope established by the bridge for the actual subject.
        scope: super::NativeScope,
    },
    /// Settle the original tool call exactly once.
    Finish {
        attempt: ObservationId,
        receipt: OutboundReceipt,
    },
}
