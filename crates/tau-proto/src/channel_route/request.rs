//! References to worker route requests. No variant retains an outbound message
//! or authorizes a send. Canonical local receive occurrences own decisions.
use serde::{Deserialize, Serialize};

use super::{RouteMember, RouteResource};
use crate::ObservationId;

/// Local worker and main creations that participated in an exact request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouteRequest {
    /// Fresh identifier on the request's original main receipt.
    pub id: ObservationId,
    /// Exact local main authorized to decide.
    pub owner: RouteMember,
    /// Worker that made the undelivered call.
    pub worker: RouteMember,
    /// Source and exact native offer captured when the request was admitted.
    pub destination: RouteRequestDestination,
}

/// Name and incarnation the main may assign in response to an open request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteRequestDestination {
    /// Authenticated remote worker and canonical main, independent of any
    /// message.
    Peer {
        /// Main in the other session selected during lookup.
        peer: crate::peer_consent::PeerEndpoint,
        /// Exact remote worker creation.
        target: RouteMember,
        /// Existing local grant when the requester already owns its half.
        prior: Option<ObservationId>,
        /// On B only, the original exact request and A-side grant.
        parent: Option<Box<crate::peer_route::PeerRouteKey>>,
    },
    /// An exact proactive offer and its separately advertised local resource.
    Native {
        /// Ordinary owner, scope and display locator from the configured
        /// bridge.
        resource: RouteResource,
        /// Fresh harness-issued offer handle; reconnecting invalidates it.
        offer: ObservationId,
    },
}

impl RouteRequestDestination {
    /// Operator-facing selection, not authority to grant the resource.
    pub fn display_source(&self) -> String {
        match self {
            Self::Native { resource, .. } => resource.locator.to_string(),
            Self::Peer { peer, target, .. } => format!("&{}/@{}", peer.session, target.agent),
        }
    }
}

/// Local receive metadata separate from the participant's message body.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteRequestReceipt {
    /// A's worker received the independently confirmed B-side result.
    PeerDecision {
        /// Original A main receipt.
        request: ObservationId,
        /// A's actual main and worker creations.
        owner: RouteMember,
        /// Exact original requester.
        worker: RouteMember,
        /// A's current assignment generation.
        grant: ObservationId,
        /// B's confirmed generation, or an explicit rejection.
        remote_grant: Option<ObservationId>,
    },
    /// Actionable receipt in the deciding main's journal.
    Requested { request: RouteRequest },
    /// The worker received the actual decision for its exact request.
    Decided {
        /// Original main receipt identifier.
        request: ObservationId,
        /// The main that actually made the decision.
        owner: RouteMember,
        /// The original worker creation.
        worker: RouteMember,
        /// Newly assigned generation, or an explicit rejection.
        granted: Option<ObservationId>,
    },
}
