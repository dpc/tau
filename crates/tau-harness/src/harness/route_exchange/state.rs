//! Bind all statements to the exact journal occurrence and both current mains.
use tau_proto::peer_lane::PeerLaneAuthority;

use super::*;

impl Harness {
    pub(in crate::harness) fn local_route_endpoint(&self) -> Option<PeerEndpoint> {
        let main = self.main_agent_id()?;
        self.exposes_peer_message(main).then_some(())?;
        let owner = self.live_consent_owner(main)?;
        Some(PeerEndpoint {
            session: self.session_runtime.current_session_id.clone(),
            main: owner.member,
        })
    }
    pub(in crate::harness) fn local_worker_grant(
        &self,
        remote: &PeerEndpoint,
        author: &RouteMember,
        target: &RouteMember,
    ) -> Option<ObservationId> {
        self.worker_landing(remote, author)
            .filter(|s| s.target == *target)?
            .assignment
    }
    pub(in crate::harness) fn peer_request_admissible(&self, r: &RouteRequest) -> bool {
        let RouteRequestDestination::Peer {
            peer,
            target,
            prior,
            parent,
        } = &r.destination
        else {
            return false;
        };
        let Some(owner) = self.local_route_endpoint() else {
            return false;
        };
        if owner.main != r.owner
            || r.worker == r.owner
            || !self.exposes_peer_message(&r.worker.agent)
            || !self
                .peer_member(&r.worker.agent)
                .is_some_and(|p| p.0 == r.worker)
            || peer.session == owner.session
            || target == &peer.main
            || self.peer_request_was_assigned(r.id)
        {
            return false;
        }
        if let Some(k) = parent
            && (k.destination != owner
                || k.origin != *peer
                || k.author != *target
                || k.target != r.worker)
        {
            return false;
        }
        let lane = self
            .peer_lanes()
            .iter()
            .find(|l| l.peer == peer.session && l.source.agent == target.agent);
        lane.map_or(prior.is_none(), |l| {
            *prior == Some(l.assignment.generation) && l.assignment.issuer == owner.main
                && l.assignment.target == r.worker && l.source == *target
                && matches!(&l.authority, PeerLaneAuthority::Independent { remote_main } if *remote_main == peer.main)
        })
    }
    pub(in crate::harness) fn peer_request_was_assigned(&self, id: ObservationId) -> bool {
        self.session_runtime
            .store
            .session(self.session_runtime.current_session_id.as_str())
            .is_some_and(|s| s.assigned_peer_request(id))
    }
    pub(in crate::harness) fn origin_key(&self, r: &RouteRequest) -> Option<PeerRouteKey> {
        let RouteRequestDestination::Peer {
            peer,
            target,
            prior,
            parent: None,
        } = &r.destination
        else {
            return None;
        };
        let origin = self.local_route_endpoint()?;
        if origin.main != r.owner {
            return None;
        }
        let grant = self.local_worker_grant(peer, target, &r.worker)?;
        if !prior.is_some_and(|g| g == grant)
            && !self
                .peer_lanes()
                .iter()
                .any(|l| l.assignment.generation == grant && l.assignment.request == Some(r.id))
        {
            return None;
        }
        Some(PeerRouteKey {
            request: r.id,
            origin,
            author: r.worker.clone(),
            destination: peer.clone(),
            target: target.clone(),
            grant,
        })
    }
    pub(in crate::harness) fn origin_route(&self, key: &PeerRouteKey) -> Option<RouteRequest> {
        let r = self.asked_route(&key.origin.main.agent, key.request)?;
        (self.origin_key(&r).as_ref() == Some(key)).then_some(r)
    }
    pub(in crate::harness) fn reciprocal_request(
        &self,
        key: &PeerRouteKey,
    ) -> Option<RouteRequest> {
        self.session_runtime.agent_store.agent(key.destination.main.agent.as_str())?
            .route_requests().find(|r| {
                r.owner == key.destination.main && r.worker == key.target
                && matches!(&r.destination, RouteRequestDestination::Peer { parent: Some(k), .. } if k.as_ref() == key)
            }).cloned()
    }
    pub(in crate::harness) fn peer_route_status(
        &self,
        key: &PeerRouteKey,
        phase: RoutePhase,
    ) -> RouteDisposition {
        let none = RouteDisposition::Unavailable;
        match phase {
            RoutePhase::Request => self
                .origin_route(key)
                .filter(|r| !self.request_decided(r))
                .map_or(none, |_| RouteDisposition::Granted(key.grant)),
            RoutePhase::Decision => {
                if self.local_route_endpoint().as_ref() != Some(&key.destination)
                    || !self
                        .peer_member(&key.target.agent)
                        .is_some_and(|p| p.0 == key.target)
                {
                    return none;
                }
                let r = self.reciprocal_request(key);
                let decided = r.as_ref().and_then(|r| self.worker_route_decision(r));
                if decided == Some(None) {
                    return RouteDisposition::Rejected;
                }
                if let Some(g) = self.local_worker_grant(&key.origin, &key.author, &key.target)
                    && (r.is_none() || decided == Some(Some(g)))
                {
                    return RouteDisposition::Granted(g);
                }
                if r.as_ref()
                    .is_some_and(|r| !self.peer_request_was_assigned(r.id))
                    && decided.is_none()
                {
                    RouteDisposition::Pending
                } else {
                    none
                }
            }
        }
    }
}
