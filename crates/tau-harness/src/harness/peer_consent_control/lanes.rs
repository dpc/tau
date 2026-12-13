//! The local main assigns an authenticated remote sender. It has no tool for
//! changing the other side's recipient.

use tau_proto::channel_route::{RouteAssignment, RoutePurpose};
use tau_proto::peer_lane::{PeerLane, PeerLaneAuthority, PeerSessionRule};

use super::*;
use crate::harness::channel_route::Forwarding;

fn peer_source(source: &str) -> Result<(tau_proto::SessionId, Option<AgentId>), &'static str> {
    let source = source
        .strip_prefix('&')
        .ok_or("peer source must start with &")?;
    let (peer, actor) = match source.split_once("/@") {
        None => (source, None),
        Some((peer, actor)) => (
            peer,
            Some(AgentId::parse(actor).map_err(|_| "invalid peer sender")?),
        ),
    };
    Ok((
        tau_proto::SessionId::parse(peer).map_err(|_| "invalid peer session")?,
        actor,
    ))
}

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

                    let (peer, actor) = peer_source(s)?;
                    if deny && target.is_some() && actor.is_none() {
                        return Err("targeted denial requires an exact peer actor");
                    }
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
                    let p = controller(peer);
                    if deny {
                        let authority = match actor {
                            Some(denied_source) => PeerLaneAuthority::Denied { denied_source },
                            None => PeerLaneAuthority::Session {
                                session_rule: PeerSessionRule::Deny,
                            },
                        };
                        let lane = self.new_peer_lane(&p, authority, target, purpose.cloned())?;
                        self.publish_peer_lane(p, SessionPeerLaneChanged::Assign(lane), Some(load));
                    } else {
                        self.query_peer_control(
                            p,
                            Operation::Assign(
                                actor,
                                target,
                                load,
                                purpose.ok_or("missing purpose")?.clone(),
                            ),
                        )?;
                    }
                }
                ("delete", Some(s), None, generation, _) => {
                    let (peer, actor) = peer_source(s)?;
                    let lane = self
                        .peer_lanes()
                        .iter()
                        .find(|l| {
                            l.peer == peer
                                && l.actor() == actor.as_ref()
                                && match &generation {
                                    Some(id) => l.assignment.generation.to_string() == *id,
                                    None => !l.outbound_denial(),
                                }
                        })
                        .ok_or("no matching peer rule at this source")?
                        .clone();
                    self.publish_peer_lane(
                        controller(peer),
                        SessionPeerLaneChanged::Clear(lane),
                        None,
                    );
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
        actor: Option<AgentId>,
        target: RouteMember,
        load: u64,
        purpose: RoutePurpose,
    ) -> Result<LookupOutcome, &'static str> {
        let connection = local.zip(remote).filter(|(l, r)| l.matches_remote(r));
        let authority = if let Some(actor) = actor {
            let source = member
                .filter(|m| m.agent == actor)
                .ok_or("exact remote sender unavailable")?;
            match connection {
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
            }
        } else {
            if connection.is_none() && (local.is_some() || remote.is_some()) {
                return Err("unmatched peer connection decision");
            }
            PeerLaneAuthority::Session {
                session_rule: PeerSessionRule::Forward {
                    remote_main,
                    connection: connection.map(|(l, r)| (l.local.generation, r.local.generation)),
                },
            }
        };
        if self.peer_member(&target.agent) != Some((target.clone(), load)) {
            return Err("worker changed");
        }
        let lane = self.new_peer_lane(p, authority, target, Some(purpose))?;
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
        purpose: Option<RoutePurpose>,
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
                purpose,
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
