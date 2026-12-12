//! Content-free lookup eligibility for a fresh first contact. A stale existing
//! route or a grant that names another worker never falls back to a request.
use tau_proto::ExternalAgentMessageRecipient as Recipient;
use tau_proto::peer_lane::PeerLaneAuthority;

use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::harness) struct RequestAuthor {
    /// Exact main issuing local policy and its current load.
    pub owner: (PeerEndpoint, u64),
    /// Worker making this tool call and its current load.
    pub worker: (RouteMember, u64),
    /// Matching preexisting assignment (never ask the main to grant it again).
    prior: Option<(PeerEndpoint, RouteMember, ObservationId)>,
}
impl Harness {
    pub(in crate::harness) fn request_author(
        &self,
        actor: &AgentId,
        session: &SessionId,
        recipient: &Recipient,
    ) -> Option<RequestAuthor> {
        let Recipient::Exact(target) = recipient else {
            return None;
        };
        let owner = self.local_route_endpoint()?;
        if owner.session == *session
            || owner.main.agent == *actor
            || !self.exposes_peer_message(actor)
        {
            return None;
        }
        let worker = self.peer_member(actor)?;
        let load = self.peer_member(&owner.main.agent)?.1;
        let existing = self
            .peer_lanes()
            .iter()
            .find(|l| l.peer == *session && l.source.agent == *target);
        let prior = if let Some(l) = existing {
            let PeerLaneAuthority::Independent { remote_main } = &l.authority else {
                return None;
            };
            if remote_main == &l.source {
                return None;
            }
            let remote = PeerEndpoint {
                session: session.clone(),
                main: remote_main.clone(),
            };
            let generation = self.local_worker_grant(&remote, &l.source, &worker.0)?;
            Some((remote, l.source.clone(), generation))
        } else {
            None
        };
        Some(RequestAuthor {
            owner: (owner, load),
            worker,
            prior,
        })
    }
    pub(in crate::harness) fn materialize_peer_route_request(
        &mut self,
        a: &RequestAuthor,
        requested: &tau_proto::ExternalAgentMessageRequest,
        snapshot: tau_proto::peer_consent::PeerConsentSnapshot,
        call: (ToolCallId, ToolName, tau_proto::ToolType),
    ) -> Result<(), String> {
        if self
            .request_author(
                &requested.sender_id,
                &requested.recipient_session_id,
                &requested.recipient,
            )
            .as_ref()
            != Some(a)
        {
            return Err("worker or route changed".into());
        }
        let peer = snapshot.endpoint.ok_or("peer main unavailable")?;
        let target = snapshot
            .member
            .filter(|m| m != &peer.main && requested.recipient == Recipient::Exact(m.agent.clone()))
            .ok_or("exact peer worker unavailable")?;
        if a.prior
            .as_ref()
            .is_some_and(|(old, m, _)| old != &peer || m != &target)
        {
            return Err("original remote worker changed".into());
        }
        self.begin_route_request(
            RouteRequest {
                id: ObservationId::random(),
                owner: a.owner.0.main.clone(),
                worker: a.worker.0.clone(),
                destination: RouteRequestDestination::Peer {
                    peer,
                    target,
                    prior: a.prior.as_ref().map(|p| p.2),
                    parent: None,
                },
            },
            requested.message.body().to_owned(),
            call,
        )
    }
}
