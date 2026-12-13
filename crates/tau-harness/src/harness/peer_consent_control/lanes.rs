//! The local main assigns an authenticated remote sender. It has no tool for
//! changing the other side's recipient.

use tau_proto::channel_route::{RouteAssignment, RoutePurpose};
use tau_proto::peer_lane::{PeerLane, PeerLaneAuthority};

use super::*;
use crate::harness::channel_route::Forwarding;

impl Harness {
    /// Handle only explicit peer sources and previously issued lane
    /// generations.
    pub(in crate::harness) fn peer_route_control(
        &mut self,
        caller: &AgentId,
        call: &AgentToolCall,
        name: &ToolName,
        purpose: Option<&RoutePurpose>,
        current: Option<u64>,
        source: Option<&str>,
    ) -> Option<Result<Option<CborValue>, &'static str>> {
        let args = &call.arguments;
        let operation = tau_proto::cbor_text_field(args, "operation")?;

        let target = tau_proto::cbor_text_field(args, "target");
        let generation = tau_proto::cbor_text_field(args, "generation");
        let old = generation
            .as_ref()
            .and_then(|id| {
                self.peer_lanes()
                    .iter()
                    .find(|l| l.assignment.generation.to_string() == *id)
            })
            .cloned();
        if !source.is_some_and(|s| s.starts_with('&')) && old.is_none() {
            return None;
        }
        Some((|| {
            let owner = self
                .live_consent_owner(caller)
                .ok_or("only the current main can assign a peer lane")?;
            if self.peer_messaging.consent_control.is_some() {
                return Err("another peer control is in progress");
            }
            let controller = |peer| Controller {
                current,
                displaced: Vec::new(),
                owner,
                peer,
                generation: self.session_runtime.current_session_generation,
                call: (call.id.clone(), name.clone(), call.tool_type),
            };
            match (operation.as_str(), source, target, generation, old) {
                ("assign" | "forward" | "deny", Some(s), target, None, None) => {
                    let deny = operation == "deny";

                    let (peer, actor) = s
                        .strip_prefix('&')
                        .and_then(|s| s.split_once("/@"))
                        .ok_or("peer source must be &session/@agent")?;
                    let peer =
                        tau_proto::SessionId::parse(peer).map_err(|_| "invalid peer session")?;
                    let actor = AgentId::parse(actor).map_err(|_| "invalid peer sender")?;
                    let target = match target {
                        Some(t) => {
                            let id =
                                AgentId::parse_reference(&t).map_err(|_| "invalid local worker")?;
                            if &id == caller {
                                return Err("target must be a distinct worker");
                            }
                            id
                        }
                        None if deny => caller.clone(),
                        None => return Err("forward requires a worker target"),
                    };
                    let (target, load) = self.peer_member(&target).ok_or("worker unavailable")?;
                    let purpose = purpose.expect("validated peer rule").clone();
                    let p = controller(peer);
                    if deny {
                        let authority = PeerLaneAuthority::Denied {
                            denied_source: actor,
                        };
                        let lane = self.new_peer_lane(&p, authority, target, purpose)?;
                        self.publish_peer_lane(p, SessionPeerLaneChanged::Assign(lane), Some(load));
                    } else {
                        self.query_peer_control(
                            p,
                            Operation::Assign(actor, target, load, purpose),
                        )?;
                    }
                }
                ("clear", None, None, Some(_), Some(lane)) => {
                    self.publish_peer_lane(
                        controller(lane.peer.clone()),
                        SessionPeerLaneChanged::Clear(lane),
                        None,
                    );
                }
                _ => return Err("invalid peer lane control"),
            }
            Ok(None)
        })())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_peer_lane(
        &self,
        p: &Controller,
        local: Option<&PeerConsent>,
        remote: Option<&PeerConsent>,
        remote_main: RouteMember,
        member: Option<RouteMember>,
        source: AgentId,
        target: RouteMember,
        load: u64,
        purpose: RoutePurpose,
    ) -> Result<LookupOutcome, &'static str> {
        let source = member
            .filter(|m| m.agent == source)
            .ok_or("exact remote sender unavailable")?;
        let authority = match local.zip(remote).filter(|(l, r)| l.matches_remote(r)) {
            _ if source != remote_main => PeerLaneAuthority::Independent {
                remote_main,
                source,
            },
            Some((l, r)) => PeerLaneAuthority::Connected {
                source,
                local_grant: l.local.generation,
                remote_grant: r.local.generation,
            },
            None if local.is_none() && remote.is_none() => PeerLaneAuthority::Independent {
                remote_main,
                source,
            },
            None => return Err("unmatched peer connection decision"),
        };
        if self.peer_member(&target.agent) != Some((target.clone(), load)) {
            return Err("worker changed");
        }
        let lane = self.new_peer_lane(p, authority, target, purpose)?;
        Ok(LookupOutcome::Lane(
            SessionPeerLaneChanged::Assign(lane),
            load,
        ))
    }

    fn new_peer_lane(
        &self,
        p: &Controller,
        authority: PeerLaneAuthority,
        target: RouteMember,
        purpose: RoutePurpose,
    ) -> Result<PeerLane, &'static str> {
        if self.session_runtime.current_session_id == p.peer {
            return Err("peer route requires a different session");
        }
        let lane = PeerLane {
            session: self.session_runtime.current_session_id.clone(),
            peer: p.peer.clone(),
            authority,
            assignment: RouteAssignment {
                current: p.current,
                request: None,
                purpose: Some(purpose),
                issuer: p.owner.member.clone(),
                target,
                generation: tau_proto::ObservationId::random(),
            },
        };
        if self.peer_lanes().iter().any(|l| lane.conflicts_with(l)) {
            return Err("clear the conflicting forward or targeted denial first");
        }
        Ok(lane)
    }

    pub(super) fn publish_peer_lane(
        &mut self,
        mut p: Controller,
        change: SessionPeerLaneChanged,
        load: Option<u64>,
    ) {
        let lane = change.lane();
        p.displaced.extend(
            self.peer_lanes()
                .iter()
                .find(|l| l.same_key(lane))
                .map(Forwarding::peer),
        );
        self.peer_messaging.consent_control = Some(Pending::Lane(p, change.clone(), load));
        self.publish_event(
            Some(super::harness_connection_id()),
            Event::SessionPeerLaneChanged(Box::new(change)),
        );
    }

    pub(in crate::harness) fn admit_peer_lane(&self, change: &SessionPeerLaneChanged) -> bool {
        let Some(Pending::Lane(p, expected, load)) = &self.peer_messaging.consent_control else {
            return false;
        };
        expected == change
            && self.pending_consent_live(p)
            && match change {
                SessionPeerLaneChanged::Clear(l) => self.peer_lanes().contains(l),
                SessionPeerLaneChanged::Assign(l) => {
                    l.authority.connection().is_none_or(|(id, _)| {
                        self.current_peer_consent(&p.peer)
                            .is_some_and(|c| c.local.generation == id)
                    }) && self
                        .peer_member(&l.assignment.target.agent)
                        .is_some_and(|(m, i)| m == l.assignment.target && Some(i) == *load)
                }
            }
    }

    pub(in crate::harness) fn finish_peer_lane(
        &mut self,
        change: &SessionPeerLaneChanged,
        admitted: bool,
    ) {
        if !matches!(&self.peer_messaging.consent_control, Some(Pending::Lane(_,expected,_)) if change==expected)
        {
            return;
        }
        let Some(Pending::Lane(mut p, ..)) = self.peer_messaging.consent_control.take() else {
            unreachable!("exact lane")
        };
        let result = match change {
            SessionPeerLaneChanged::Assign(l) if admitted && self.peer_lanes().contains(l) => {
                self.notify_route_change(
                    p.displaced.pop(),
                    Some(Forwarding::peer(l)),
                    false,
                    p.call,
                );
                return;
            }
            SessionPeerLaneChanged::Clear(l) if admitted && !self.peer_lanes().contains(l) => {
                self.notify_route_change(Some(Forwarding::peer(l)), None, false, p.call);
                return;
            }
            _ => Err("peer lane was not committed"),
        };
        self.resolve_peer_control(p, result);
    }
}
