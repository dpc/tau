//! Peer-lane policy and read-only selection evidence. No value in this
//! module can deliver a message without the original transport callback.

use serde::{Deserialize, Serialize};

use crate::channel_route::{RouteAssignment, RouteMember};
use crate::peer_consent::PeerConsent;
use crate::{AgentId, ObservationId, SessionId};

/// A negotiated connected operation. Older peers cannot silently discard the
/// pin by decoding this as their ordinary raw-address RPC.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConnectedPeerRequest<T> {
    /// Selection and grants being exercised by this exact operation.
    pub pin: PeerMessagePin,
    /// Existing immutable message or callback data.
    pub request: T,
}

/// One direct main or exact worker operation on an admitted exact-session
/// socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DirectPeerRequest<T> {
    /// Live receiver selection bound to the body and the reciprocal callback.
    pub pin: DirectPeerPin,
    /// Ordinary message or callback data.
    pub request: T,
}

/// Both canonical creation identities and the current destination load.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DirectPeerPin {
    /// Main owning the sender’s local messaging authority.
    pub origin: crate::peer_consent::PeerEndpoint,
    /// Main owning the receiver policy.
    pub destination: crate::peer_consent::PeerEndpoint,
    /// Exact worker and local assignment at origin for a direct send.
    /// Absent for stateless main contact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<PeerLaneSelection>,
    /// Independently observed receiver load and process binding.
    pub selected: PeerLaneSelection,
    /// Original delegate's exact peer creation when only main receives the
    /// message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intended_worker: Option<RouteMember>,
}

impl DirectPeerPin {
    /// A delegation crosses between a main and a worker in either direction.
    pub fn supported_by(&self, version: crate::ProtocolVersion) -> bool {
        if self.intended_worker.is_some() {
            return version.supports_worker_fallback();
        }
        match (self.worker.is_some(), self.selected.assignment.is_some()) {
            (false, false) => version.supports_direct_peer_messages(),
            (true, true) => version.supports_worker_routes(),
            _ => version.supports_peer_main_delegation(),
        }
    }
}

/// One rule on `&session` or the authenticated source `&session/@actor`. The
/// sender and delegate are durable creation identities. Replacing either main's
/// consent or either worker does not transfer the assignment.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerLane {
    /// Local session that controls the assignment.
    pub session: SessionId,
    /// Session whose authenticated sender selects this lane.
    pub peer: SessionId,
    /// A connected source or an independent local delegation.
    #[serde(flatten)]
    pub authority: PeerLaneAuthority,
    /// Local owner, delegate and generation.
    pub assignment: RouteAssignment,
}

impl PeerLane {
    /// Exact selector, absent on session prefixes.
    pub fn actor(&self) -> Option<&AgentId> {
        match &self.authority {
            PeerLaneAuthority::Session { .. } => None,
            PeerLaneAuthority::Denied { denied_source } => Some(denied_source),
            PeerLaneAuthority::Connected { source, .. }
            | PeerLaneAuthority::Independent { source, .. } => Some(&source.agent),
        }
    }

    /// Only positive grants bind a send destination, at most main for a prefix.
    pub fn source(&self) -> Option<&RouteMember> {
        match &self.authority {
            PeerLaneAuthority::Session { session_rule } => match session_rule {
                PeerSessionRule::Deny => None,
                PeerSessionRule::Forward { remote_main, .. } => Some(remote_main),
            },
            PeerLaneAuthority::Denied { .. } => None,
            PeerLaneAuthority::Connected { source, .. }
            | PeerLaneAuthority::Independent { source, .. } => Some(source),
        }
    }

    /// A standing outbound denial must be cleared before granting the same
    /// pair.
    pub fn conflicts_with(&self, other: &Self) -> bool {
        self.peer == other.peer
            && self.actor() == other.actor()
            && ((!self.denied() && other.denies_worker(&self.assignment.target.agent))
                || (!other.denied() && self.denies_worker(&other.assignment.target.agent)))
    }

    /// An outbound denial is scoped to one local worker, separate from ingress.
    pub fn outbound_denial(&self) -> bool {
        self.denied() && self.assignment.target != self.assignment.issuer
    }

    /// A denied route confers no messaging authority.
    pub fn denied(&self) -> bool {
        self.source().is_none()
    }

    /// Match even after worker replacement: a stale denial never authorizes a
    /// send.
    pub fn denies_worker(&self, worker: &AgentId) -> bool {
        self.outbound_denial() && self.assignment.target.agent == *worker
    }

    /// Match the rule slot, independently of its current generation.
    pub fn same_key(&self, other: &Self) -> bool {
        self.peer == other.peer
            && self.actor() == other.actor()
            && match (self.outbound_denial(), other.outbound_denial()) {
                (true, true) => self.assignment.target.agent == other.assignment.target.agent,
                (false, false) => true,
                _ => false,
            }
    }
}

/// A session-wide receive rule never delegates sends to remote workers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerSessionRule {
    /// Reject ingress even when the peer was offline at rule creation.
    Deny,
    /// Delegate the pinned main conversation and select unmatched inbound
    /// actors.
    Forward {
        /// Canonical remote owner when main installed the rule.
        remote_main: RouteMember,
        /// Local and remote consent generations for a connected delegation.
        connection: Option<(ObservationId, ObservationId)>,
    },
}

/// Source of authority for this one receiving assignment.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum PeerLaneAuthority {
    /// Session prefix, distinguished from every exact actor on the wire.
    Session {
        /// Receiver-local policy for otherwise unmatched actors.
        session_rule: PeerSessionRule,
    },
    /// A negative rule. Targeting the issuer denies inbound traffic; a worker
    /// target denies only that worker's outbound contact with this actor.
    Denied {
        /// Negative policy uses only the name, even if the peer is offline.
        denied_source: AgentId,
    },
    /// A lane on a pre-existing bilateral session connection.
    Connected {
        /// Exact authenticated remote actor.
        source: RouteMember,
        /// Grant of the local canonical main.
        local_grant: ObservationId,
        /// Reciprocating grant of the remote main.
        remote_grant: ObservationId,
    },
    /// Independent delegation. When the source is the remote main, the
    /// delegate may reply to that main. Unassigned worker traffic reaches main.
    Independent {
        /// Exact authenticated remote actor.
        source: RouteMember,
        /// Remote canonical main observed when the route was assigned.
        remote_main: RouteMember,
    },
}

impl PeerLaneAuthority {
    /// Existing connection controls can exercise only lanes issued on that
    /// connection.
    pub fn connection(&self) -> Option<(ObservationId, ObservationId)> {
        match self {
            Self::Session {
                session_rule: PeerSessionRule::Forward { connection, .. },
            } => *connection,
            Self::Connected {
                local_grant,
                remote_grant,
                ..
            } => Some((*local_grant, *remote_grant)),
            _ => None,
        }
    }
}

/// Change at most one exact source lane; clear names its previous assignment
/// so a delayed clear cannot remove a replacement.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum SessionPeerLaneChanged {
    /// Move future selections on this source to the named worker.
    Assign(PeerLane),
    /// Remove exactly this prior assignment.
    Clear(PeerLane),
}

impl SessionPeerLaneChanged {
    /// Return the lane used for identity, lookup and session ownership.
    pub fn lane(&self) -> &PeerLane {
        match self {
            Self::Assign(lane) | Self::Clear(lane) => lane,
        }
    }
}

/// Content-free query on a mutually consenting pair. A query's caller data
/// is a selector, not an authenticated send or authority to modify policy.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerLaneQuery {
    /// Current affirmative intent of the initiating session.
    pub grant: PeerConsent,
    /// Which exact identity to resolve.
    pub operation: PeerLaneOperation,
}

/// Each query resolves either a remote actor for a main's assignment or
/// the receiver's independently chosen destination for the claimed sender.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "operation", content = "actor", rename_all = "snake_case")]
pub enum PeerLaneOperation {
    /// Look up one exact remote member for a source lane.
    Member(AgentId),
    /// Exact request eligibility, before the caller discloses any message.
    RequestMember {
        target: AgentId,
        author: RouteMember,
    },
    /// Select under receiver-local policy. Callback must still prove this
    /// sender, and both ends must recheck all live authorization.
    Select(RouteMember),
}

/// Receiver-owned selection pinned before any message bytes leave the
/// sender. Ordinary main selection has no local assignment generation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerLaneSelection {
    /// Live load of the canonical main authorizing this receiver's route.
    pub owner_incarnation: u64,
    /// Local endpoint selected by the receiving harness.
    pub target: RouteMember,
    /// Process-local loaded generation of the selected agent.
    pub incarnation: u64,
    /// Fresh run binding, so equal incarnation counters cannot cross restart.
    pub binding: ObservationId,
    /// Receiver-local assignment, absent only on ordinary main selection.
    pub assignment: Option<ObservationId>,
}

/// Evidence compared against the exact pending outbound operation by the
/// sender's live callback and revalidated at local receive commit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PeerMessagePin {
    /// Live load of the main whose authority the sender is exercising.
    pub owner_incarnation: u64,
    /// Sender's committed local consent at admission.
    pub origin: PeerConsent,
    /// Receiver's independently sourced consent at selection.
    pub destination: PeerConsent,
    /// Actual author, including durable creation identity.
    pub actor: RouteMember,
    /// Sender-side live load generation, rechecked at callback.
    pub incarnation: u64,
    /// Sender's scoped grant; absent only for the canonical main.
    pub delegation: Option<ObservationId>,
    /// Independent receiver-local selection and its live endpoint.
    pub selected: PeerLaneSelection,
    /// Original delegate's exact peer creation when only main receives the
    /// message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intended_worker: Option<RouteMember>,
}

/// Durable identity retained alongside a newly held outbound review. A later
/// explicit release can use a fresh connection only to the same participants.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HeldPeerTarget {
    /// Worker who authored this exact occurrence.
    pub sender: RouteMember,
    /// Original remote main and session identity.
    pub destination: crate::peer_consent::PeerEndpoint,
    /// Exact independently selected recipient before retention.
    pub selected: RouteMember,
}

impl PeerMessagePin {
    /// Drop all live admission evidence before journaling a held review.
    pub fn held_target(&self) -> HeldPeerTarget {
        HeldPeerTarget {
            sender: self.actor.clone(),
            destination: self.destination.local.owner.clone(),
            selected: self.selected.target.clone(),
        }
    }
}
