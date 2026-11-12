//! Requester-directed reconciliation of current scheduler ownership.

use serde::{Deserialize, Serialize};

use crate::{AgentId, MessageFactId, SessionId};

/// Query one currently loaded recipient without loading journals or starting
/// it.
///
/// Publisher identity comes from the configured MessageBridge connection, never
/// from this payload. The result is a point-in-time scheduler snapshot, not a
/// delivery receipt or an acceptance lookup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePendingRequest {
    /// Fresh attempt correlation, nonempty and at most 128 UTF-8 bytes.
    pub request_id: String,
    /// Exact currently attached session.
    pub session_id: SessionId,
    /// Recipient whose existing scheduler obligations should be inspected.
    pub agent_id: AgentId,
}

/// Reply sent only to the connection that requested reconciliation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePendingResult {
    /// Original request correlation.
    pub request_id: String,
    /// Current scheduler knowledge, or an explicit inability to establish it.
    pub outcome: MessagePendingOutcome,
}

/// Scheduler ownership is independent of retained acceptance and provider work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MessagePendingOutcome {
    /// Complete current set of this publisher's pending delivered-message IDs.
    ///
    /// Includes passive, future, deferred and dormant-branch wakes. Selection
    /// or explicit retirement removes ownership even if no provider call
    /// happens. IDs are unique and sorted. Edits/reactions referencing a
    /// message are not new delivered-message identities. An empty set does
    /// not prove delivery.
    Snapshot {
        /// Publisher-scoped IDs still owned by the recipient's scheduler.
        message_ids: Vec<MessageFactId>,
    },
    /// No authoritative loaded runtime is available; do not infer an empty set.
    Unknown {
        /// Diagnostic explanation, not a machine-readable policy.
        reason: String,
    },
    /// This request lacks current authority or valid correlation/session scope.
    Rejected {
        /// Diagnostic explanation, not a machine-readable policy.
        reason: String,
    },
}

#[cfg(test)]
mod tests;
