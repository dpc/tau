//! Metadata-only worker-route coordination between exact-session harnesses. No
//! message, attachment, purpose, bearer capability or tool call crosses here.
use serde::{Deserialize, Serialize};

use crate::ObservationId;
use crate::channel_route::RouteMember;
use crate::peer_consent::PeerEndpoint;

/// Exact request owner, receiver, workers and the initiating assignment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerRouteKey {
    /// A's immutable local request occurrence.
    pub request: ObservationId,
    /// A's actual canonical main.
    pub origin: PeerEndpoint,
    /// A's initiating worker.
    pub author: RouteMember,
    /// B's original canonical main.
    pub destination: PeerEndpoint,
    /// Exact worker addressed in B.
    pub target: RouteMember,
    /// Exact A-side assignment authorizing these two workers.
    pub grant: ObservationId,
}
/// Which journal owner must independently confirm the requested transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePhase {
    /// A's grant and request before contacting B's main.
    Request,
    /// B's decision before notifying A's worker.
    Decision,
}
/// Read or nudge one half; only a fresh callback can authorize a new receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteExchange {
    /// Read a currently committed local disposition.
    Read,
    /// Prompt a callback to the independent owning harness.
    Notify,
}
/// One correlated, content-free control frame.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerRouteQuery {
    /// Fresh socket correlation.
    pub nonce: ObservationId,
    /// Exact originally observed participants and grant.
    pub key: PeerRouteKey,
    /// Request or decision owner to consult.
    pub phase: RoutePhase,
    /// Pure lookup or callback-triggering nudge.
    pub operation: RouteExchange,
}
/// Only the current owner may confirm these facts to its counterparty.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteDisposition {
    /// No current matching request or its original authority expired.
    Unavailable,
    /// The owning main has an accepted request for the local grant.
    Pending,
    /// Exact confirmed assignment generation (not a transfer of authority).
    Granted(ObservationId),
    /// The deciding main explicitly rejected this request.
    Rejected,
    /// A accepted the terminal worker receipt.
    Notified,
}
/// Reply on the original admitted socket.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerRouteResponse {
    /// Correlation from the actual request on this socket.
    pub nonce: ObservationId,
    /// Local status, derived only from journal and live authority.
    pub outcome: RouteDisposition,
}
