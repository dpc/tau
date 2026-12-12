//! Independent local assignments to a worker. Only worker-to-worker sends
//! require a reciprocal assignment.
use tau_proto::channel_route::RouteMember;
use tau_proto::peer_consent::PeerEndpoint;
use tau_proto::peer_lane::{DirectPeerPin, PeerLane, PeerLaneAuthority, PeerLaneSelection};
use tau_proto::{AgentId, ExternalAgentMessageRecipient as Recipient, ObservationId, SessionId};

use super::Harness;

/// Original local worker and the exact peer main and worker named by its grant.
#[derive(Clone, Eq, PartialEq)]
pub(super) struct WorkerAuthor {
    /// Current local canonical owner.
    pub origin: PeerEndpoint,
    /// Original independently observed remote owner.
    destination: PeerEndpoint,
    /// Only this remote actor creation can answer the selection.
    target: RouteMember,
    /// Pinned local worker assignment and load.
    pub worker: PeerLaneSelection,
}

impl WorkerAuthor {
    /// A delegate can address the exact main that owns this conversation.
    pub(super) fn to_main(&self) -> bool {
        self.target == self.destination.main
    }

    pub(super) fn pin(
        &self,
        peer: Option<PeerEndpoint>,
        selected: PeerLaneSelection,
    ) -> Option<DirectPeerPin> {
        (peer.as_ref() == Some(&self.destination)
            && selected.target == self.target
            && selected.assignment.is_none() == self.to_main())
        .then(|| DirectPeerPin {
            origin: self.origin.clone(),
            destination: self.destination.clone(),
            worker: Some(self.worker.clone()),
            selected,
        })
    }
}

impl Harness {
    /// Materialize only the actual committed delegate. All identities and the
    /// process binding are compared again at callback or receiver publication.
    pub(super) fn worker_lane_endpoint(
        &self,
        lane: &PeerLane,
    ) -> Option<(PeerEndpoint, PeerLaneSelection)> {
        let owner = self.live_consent_owner(self.main_agent_id()?)?;
        let a = &lane.assignment;
        let (target, incarnation) = self.peer_member(&a.target.agent)?;
        (owner.member == a.issuer
            && target == a.target
            && self.exposes_peer_message(&owner.member.agent))
        .then(|| {
            (
                PeerEndpoint {
                    session: self.session_runtime.current_session_id.clone(),
                    main: owner.member,
                },
                PeerLaneSelection {
                    owner_incarnation: owner.incarnation,
                    target,
                    incarnation,
                    binding: *self
                        .peer_messaging
                        .lane_binding
                        .get_or_init(ObservationId::random),
                    assignment: Some(a.generation),
                },
            )
        })
    }

    pub(super) fn worker_author(
        &self,
        actor: &AgentId,
        peer: &SessionId,
        recipient: &Recipient,
    ) -> Option<WorkerAuthor> {
        let lane = self.peer_lanes().iter().find(|l| {
            &l.peer == peer && &l.assignment.target.agent == actor && match recipient {
                Recipient::Exact(target) => &l.source.agent == target,
                Recipient::BareEntrypoint => matches!(&l.authority, PeerLaneAuthority::Independent { remote_main } if remote_main == &l.source),
            }
        })?;
        let PeerLaneAuthority::Independent { remote_main } = &lane.authority else {
            return None;
        };
        if remote_main == &lane.source && !self.unconnected_peer(peer) {
            return None;
        }
        let (origin, worker) = self.worker_lane_endpoint(lane)?;
        self.exposes_peer_message(actor).then(|| WorkerAuthor {
            origin,
            destination: PeerEndpoint {
                session: peer.clone(),
                main: remote_main.clone(),
            },
            target: lane.source.clone(),
            worker,
        })
    }

    pub(super) fn worker_landing(
        &self,
        peer: &PeerEndpoint,
        actor: &RouteMember,
    ) -> Option<PeerLaneSelection> {
        if actor.agent == peer.main.agent {
            return None;
        }
        let lane = self.peer_lanes().iter().find(|l| l.peer == peer.session && l.source == *actor && matches!(&l.authority,PeerLaneAuthority::Independent{remote_main} if *remote_main == peer.main))?;
        self.worker_lane_endpoint(lane)
            .map(|(_, selection)| selection)
    }
}
