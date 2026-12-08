use serde::{Deserialize, Serialize};

use super::{NativeScope, RouteLocator};
use crate::{AgentId, ExtensionName, ObservationId, SessionId};

/// Exact identity of a loaded session member, independent of display alias.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouteMember {
    /// Concrete agent in this session.
    pub agent: AgentId,
    /// Observation ID of its immutable first journal record.
    pub creation: ObservationId,
}

/// A main's complete delegation on one authenticated resource.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouteAssignment {
    /// Immutable identity of the ordinary owner authorizing this assignment.
    pub issuer: RouteMember,
    /// Exact delegate; never a role, display name or alias.
    pub target: RouteMember,
    /// Fresh identity for this assignment, including reassignments to the same
    /// worker.
    pub generation: ObservationId,
}

/// Stable session policy change. Replay folds this record without contacting a
/// bridge.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionChannelRouteChanged {
    /// Session whose control journal owns the assignment.
    pub session_id: SessionId,
    /// Harness-authenticated configured bridge instance.
    pub instance: ExtensionName,
    /// Bridge-authenticated installation and native resource; must be stable.
    pub scope: NativeScope,
    /// Last known display locator, for operator inspection only.
    pub locator: RouteLocator,
    /// Assign a new owner, or remove only this exact native assignment.
    pub assignment: Option<RouteAssignment>,
}
