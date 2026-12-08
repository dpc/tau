//! Exact-session route requests. Original message bodies stay with the local
//! main.
use tau_proto::ObservationId;
use tau_proto::channel_route::{
    RouteMember, RouteRequest, RouteRequestDestination, RouteRequestReceipt,
};
use tau_proto::peer_consent::PeerEndpoint;
use tau_proto::peer_route::*;

use super::*;
mod author;
pub(super) use author::RequestAuthor;
mod control;
pub(super) mod io;
mod receipts;
mod state;
pub(super) use receipts::ControlReceipt;
/// Local completion of one bounded metadata-only socket exchange.
pub(super) struct PendingExchange {
    pub key: PeerRouteKey,
    pub phase: RoutePhase,
    pub action: Advance,
    pub generation: SessionGeneration,
}
pub(super) enum Advance {
    Outbound,
    Inbound(ConnectionId, ObservationId),
}
