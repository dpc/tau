//! Independent worker-to-worker assignments. A local route can be installed
//! first; message submission always requires two matching live decisions.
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
    /// Only this remote worker creation can answer the selection.
    target: RouteMember,
    /// Pinned local worker assignment and load.
    pub worker: PeerLaneSelection,
}

impl WorkerAuthor {
    pub(super) fn pin(
        &self,
        peer: Option<PeerEndpoint>,
        selected: PeerLaneSelection,
    ) -> Option<DirectPeerPin> {
        (peer.as_ref() == Some(&self.destination)
            && selected.target == self.target
            && selected.assignment.is_some())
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
    fn worker_lane_endpoint(&self, lane: &PeerLane) -> Option<(PeerEndpoint, PeerLaneSelection)> {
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
        let Recipient::Exact(target) = recipient else {
            return None;
        };
        let lane = self.peer_lanes().iter().find(|l| {
            &l.peer == peer && &l.source.agent == target && &l.assignment.target.agent == actor
        })?;
        let PeerLaneAuthority::Workers { remote_main } = &lane.authority else {
            return None;
        };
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
        let lane = self.peer_lanes().iter().find(|l| l.peer == peer.session && l.source == *actor && matches!(&l.authority,PeerLaneAuthority::Workers{remote_main} if *remote_main == peer.main))?;
        self.worker_lane_endpoint(lane)
            .map(|(_, selection)| selection)
    }
}
