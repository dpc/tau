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
    /// An exact proactive offer and its separately advertised local resource.
    Native {
        /// Ordinary owner, scope and display locator from the configured
        /// bridge.
        resource: RouteResource,
        /// Fresh harness-issued offer handle; reconnecting invalidates it.
        offer: ObservationId,
    },
}

/// Local receive metadata separate from the participant's message body.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteRequestReceipt {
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
