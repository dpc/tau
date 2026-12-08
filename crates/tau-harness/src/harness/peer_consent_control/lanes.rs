//! The local main assigns an authenticated remote sender. It has no tool for
//! changing the other side's recipient.

use tau_proto::channel_route::RouteAssignment;
use tau_proto::peer_lane::PeerLane;

use super::*;

impl Harness {
    /// Handle only explicit peer sources and previously issued lane
    /// generations.
    pub(in crate::harness) fn peer_route_control(
        &mut self,
        caller: &AgentId,
        call: &AgentToolCall,
        name: &ToolName,
    ) -> Option<Result<Option<CborValue>, &'static str>> {
        let args = &call.arguments;
        let operation = tau_proto::cbor_text_field(args, "operation")?;
        let source = tau_proto::cbor_text_field(args, "source");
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
        if !source.as_deref().is_some_and(|s| s.starts_with('&')) && old.is_none() {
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
                owner,
                peer,
                generation: self.session_runtime.current_session_generation,
                call: (call.id.clone(), name.clone(), call.tool_type),
            };
            match (operation.as_str(), source, target, generation, old) {
                ("assign", Some(s), Some(t), None, None) => {
                    let (peer, actor) = s
                        .strip_prefix('&')
                        .and_then(|s| s.split_once("/@"))
                        .ok_or("peer source must be &session/@agent")?;
                    let peer =
                        tau_proto::SessionId::parse(peer).map_err(|_| "invalid peer session")?;
                    let actor = AgentId::parse(actor).map_err(|_| "invalid peer sender")?;
                    let target = AgentId::parse(t.trim_start_matches('@'))
                        .map_err(|_| "invalid local worker")?;
                    if &target == caller {
                        return Err("assignment requires a distinct worker");
                    }
                    let (target, load) = self.peer_member(&target).ok_or("worker unavailable")?;
                    self.query_peer_control(
                        controller(peer),
                        Operation::Assign(actor, target, load),
                    )?;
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

    /// Add peer rules to the existing route catalog without exposing a send
    /// capability.
    pub(in crate::harness) fn peer_lane_rows(
        &self,
    ) -> impl Iterator<Item = serde_json::Value> + '_ {
        self.peer_lanes().iter().map(row)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_peer_lane(
        &self,
        p: &Controller,
        local: Option<&PeerConsent>,
        remote: Option<&PeerConsent>,
        member: Option<RouteMember>,
        source: AgentId,
        target: RouteMember,
        load: u64,
    ) -> Result<LookupOutcome, &'static str> {
        let (local, remote) = local
            .zip(remote)
            .filter(|(l, r)| l.matches_remote(r))
            .ok_or("bilateral peer consent required")?;
        let source = member
            .filter(|m| m.agent == source)
            .ok_or("exact remote sender unavailable")?;
        if self.peer_member(&target.agent) != Some((target.clone(), load)) {
            return Err("worker changed");
        }
        let lane = PeerLane {
            session: local.local.owner.session.clone(),
            peer: p.peer.clone(),
            local_grant: local.local.generation,
            remote_grant: remote.local.generation,
            source,
            assignment: RouteAssignment {
                issuer: p.owner.member.clone(),
                target,
                generation: tau_proto::ObservationId::random(),
            },
        };
        Ok(LookupOutcome::Lane(
            SessionPeerLaneChanged::Assign(lane),
            load,
        ))
    }

    pub(super) fn publish_peer_lane(
        &mut self,
        p: Controller,
        change: SessionPeerLaneChanged,
        load: Option<u64>,
    ) {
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
                    self.current_peer_consent(&p.peer)
                        .is_some_and(|c| c.local.generation == l.local_grant)
                        && self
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
        let Some(Pending::Lane(p, ..)) = self.peer_messaging.consent_control.take() else {
            unreachable!("exact lane")
        };
        let result = match change {
            SessionPeerLaneChanged::Assign(l) if admitted && self.peer_lanes().contains(l) => {
                Ok(tau_proto::json_to_cbor(&row(l)))
            }
            SessionPeerLaneChanged::Clear(l) if admitted && !self.peer_lanes().contains(l) => {
                Ok(CborValue::Text("cleared".into()))
            }
            _ => Err("peer lane was not committed"),
        };
        self.resolve_peer_control(p, result);
    }
}

fn row(l: &PeerLane) -> serde_json::Value {
    serde_json::json!({"source":format!("&{}/@{}",l.peer,l.source.agent),"target":l.assignment.target.agent,"generation":l.assignment.generation})
}
