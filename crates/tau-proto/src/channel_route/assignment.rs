use serde::{Deserialize, Serialize};

use super::{NativeScope, RouteLocator};
use crate::{AgentId, ExtensionName, ObservationId, SessionId};

/// The local main's explanation for delegating a route. It grants no authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RoutePurpose(String);

impl TryFrom<String> for RoutePurpose {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.trim().is_empty() || value.len() > 4096 {
            return Err("route purpose must be nonblank and at most 4096 bytes");
        }
        Ok(Self(value))
    }
}

impl RoutePurpose {
    /// Borrow the main-authored explanation verbatim.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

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
    /// Optional occurrence in the issuer's journal selected for explicit local
    /// forwarding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    /// Explanation recorded by the issuer, absent when none was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<RoutePurpose>,
    /// Original request for a decision-scoped assignment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<ObservationId>,
    /// Immutable identity of the ordinary owner authorizing this assignment.
    pub issuer: RouteMember,
    /// Exact delegate, or the issuer for an inbound denial.
    pub target: RouteMember,
    /// Fresh identity for this assignment, including reassignments to the same
    /// worker.
    pub generation: ObservationId,
}

impl RouteAssignment {
    /// No delegate: the main refuses incoming messages on this scope.
    pub fn denies_inbound(&self) -> bool {
        self.target == self.issuer
    }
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
