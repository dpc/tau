//! Volatile ownership transfer for an already-open native conversation.
use serde::{Deserialize, Serialize};

use super::{RouteEndpoint, RouteResource};
use crate::{ObservationId, SessionId, ToolName};

/// Opt-in discovery for one new, unassigned incarnation, initially at revision
/// zero.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandoffSlot {
    /// Live native identity, printable selector and ordinary issuer. The last
    /// locator segment is an unqualified name equal to the live incarnation.
    pub resource: RouteResource,
    /// Native alias accepted by this provider.
    pub alias: String,
    /// Ordinary native tool whose current main grant is required.
    pub backing: ToolName,
    /// Same provider's restricted conversation-only tool.
    pub scoped: ToolName,
}

/// Exact slot, loaded endpoints and assignment for scoped native admission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandoffBinding {
    /// Original advertised incarnation.
    pub slot: HandoffSlot,
    /// Current slot ownership revision (pre-transition for control).
    pub revision: u64,
    /// Canonical main whose existing authority is delegated.
    pub issuer: RouteEndpoint,
    /// Actual loaded worker.
    pub target: RouteEndpoint,
    /// Unique per assignment, including reassignment to the same worker.
    pub generation: ObservationId,
}
impl HandoffBinding {
    /// Assignment-specific tool argument; stale model surfaces cannot name a
    /// replacement.
    pub fn selector(&self) -> String {
        format!("{}@{}", self.slot.alias, self.generation)
    }
}

/// Directed control, applied atomically under the adapter's native slot lock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandoffInvoke {
    /// Current harness session.
    pub session_id: SessionId,
    /// Single-use dispatch correlation on the authenticated connection.
    pub attempt: ObservationId,
    /// Exact expected slot and ownership transition.
    pub binding: HandoffBinding,
    /// False assigns an unassigned slot; true reclaims this exact delegation.
    pub reclaim: bool,
}

/// Adapter-owned discovery, retirement and completion, never replayed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum HandoffRequest {
    /// Advertise only a freshly created slot, after verifying its native grant.
    Advertise { slot: HandoffSlot },
    /// Remove exactly one incarnation, including any offered tool capability.
    Retire { resource: RouteResource },
    /// None confirms application and one revision increment; Some means no
    /// change.
    Finish {
        attempt: ObservationId,
        error: Option<String>,
    },
}
