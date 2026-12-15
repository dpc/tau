//! Content-free identities and local consent for a connected peer lane.

use serde::{Deserialize, Serialize};

use crate::channel_route::RouteMember;
use crate::{ObservationId, SessionId};

/// A session and its original canonical main. Reusing a printable session
/// name with a new main journal does not restore the old identity.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerEndpoint {
    /// Exact session address.
    pub session: SessionId,
    /// Immutable creation identity of the main that owns local policy.
    pub main: RouteMember,
}

/// A local main's affirmative intent toward one identified remote session.
/// The generation is a public correlation identifier, not a secret or proof
/// of authority. Consumers must obtain each side from its owning harness.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerOffer {
    /// Harness whose canonical main made this offer.
    pub owner: PeerEndpoint,
    /// Only endpoint that may reciprocate.
    pub peer: PeerEndpoint,
    /// Fresh identifier for this intent, retained across retries.
    pub generation: ObservationId,
}

/// One side of a bilateral link. Only the owning session can commit its
/// state. Neither this value nor a replay of it establishes connectivity.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerConsent {
    /// Current intent of the local canonical main.
    pub local: PeerOffer,
    /// Exact reciprocating generation, once verified and accepted.
    pub accepted: Option<ObservationId>,
}

impl PeerConsent {
    /// Tests the two independently sourced decisions for an exact match.
    /// A caller must separately recheck endpoint identity and current policy.
    #[must_use]
    pub fn matches_remote(&self, remote: &Self) -> bool {
        self.local.owner.session != self.local.peer.session
            && self.local.owner == remote.local.peer
            && self.local.peer == remote.local.owner
            && (self.accepted.is_some() || remote.accepted.is_some())
            && self.accepted.is_none_or(|id| id == remote.local.generation)
            && remote.accepted.is_none_or(|id| id == self.local.generation)
    }
}

/// One canonical-main decision about a particular local offer. Acceptance
/// and revocation name the original generation, so a delayed decision cannot
/// silently mutate a replacement connection to the same address.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionPeerConsentChanged {
    /// Exact participants and local generation affected by the transition.
    pub offer: PeerOffer,
    /// Operation authorized by the local main.
    pub decision: PeerDecision,
}

/// A content-free transition; no variant carries a message or requests I/O.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerDecision {
    /// Open an offer; this alone never allows ordinary traffic.
    Offer,
    /// Bind to the reciprocating harness's exact live offer generation.
    Accept(ObservationId),
    /// Withdraw only the named local offer and its acceptance.
    Revoke,
}

/// Logical directions offered by a probe's caller, never TCP/socket direction.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum PeerDirections {
    /// From the caller to the queried session.
    Outgoing,
    /// From the queried session to the caller.
    Incoming,
    /// Both directions are acceptable for a control-plane operation.
    Either,
}

/// Content-free read over an exact-session peer socket. The selector filters
/// the response; it neither authenticates the caller nor modifies any grant.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerConsentProbe {
    /// Directions authorized locally, authenticated by exact callback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directions: Option<PeerDirections>,

    /// Fresh correlation bound to one socket exchange.
    pub request: ObservationId,
    /// Only return a local grant that names this exact counterparty.
    pub counterparty: PeerEndpoint,
    /// One exact member lookup or scoped worker selection, independent of
    /// session consent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<crate::peer_lane::PeerLaneOperation>,
    /// Opt-in 29.18 member lookup or receiver-owned selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<Box<crate::peer_lane::PeerLaneQuery>>,
}

impl PeerConsentProbe {
    /// A sender may ask for both forms of proof only for the same exact
    /// worker and owner. The receiver evaluates the grants independently.
    pub fn has_consistent_selectors(&self) -> bool {
        use crate::peer_lane::PeerLaneOperation::Select;
        match (&self.lane, &self.worker) {
            (Some(lane), Some(worker)) => {
                lane.grant.local.owner == self.counterparty
                    && matches!((&lane.operation, worker), (Select(a), Select(b)) if a == b)
            }
            _ => true,
        }
    }
}

/// Current affirmative intent of the probed session, if any. A missing
/// endpoint means no eligible canonical main was available at the probe.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerConsentSnapshot {
    /// Original request correlation.
    pub request: ObservationId,
    /// Verified identity of the currently eligible local main.
    pub endpoint: Option<PeerEndpoint>,
    /// Single local grant matching the endpoint and queried counterparty.
    pub consent: Option<PeerConsent>,
    /// One exact member from a negotiated lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<RouteMember>,
    /// Independent recipient selection under the live negotiated grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<crate::peer_lane::PeerLaneSelection>,
    /// Landing selected by an independently assigned worker route.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_selection: Option<crate::peer_lane::PeerLaneSelection>,
}
