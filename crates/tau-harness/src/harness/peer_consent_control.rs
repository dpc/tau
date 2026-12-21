//! Canonical-main control for one bilateral peer relation. A socket response
//! is an observation; only a successful local journal publication changes
//! intent.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tau_proto::channel_route::RouteMember;
use tau_proto::peer_consent::*;
use tau_proto::peer_lane::{PeerLaneOperation, PeerLaneQuery, SessionPeerLaneChanged};

mod lanes;
use super::channel_route::{ControlDisplay, Forwarding};
use super::subagents_tool::PeerIoPermit;
use super::*;
use crate::event::{HarnessCommand, HarnessEvent};

/// Live owner of one asynchronous tool call, discarded on restart.
pub(super) enum Pending {
    /// Only a content-free response to this exact query can resume the caller.
    Lookup(
        Controller,
        Operation,
        tau_proto::ObservationId,
        Arc<AtomicBool>,
    ),
    /// Only this exact protected fact can settle the caller.
    Publication(Controller, SessionPeerConsentChanged),
    /// Exact candidate assignment or clear and the target load at selection.
    Lane(Controller, SessionPeerLaneChanged, Option<u64>),
}

/// Bound retained continuations even when publications stall after socket I/O.
const MAX_PEER_CONTROLS: usize = 64;

/// Consent changes can invalidate every lane for a peer. A lane write
/// reserves one source, including the session default (no actor).
enum Scope<'a> {
    Inspect,
    Consent,
    Lane(Option<&'a AgentId>),
}

impl Pending {
    fn publishes_consent(&self, change: &SessionPeerConsentChanged) -> bool {
        matches!(self, Self::Publication(_, expected) if expected == change)
    }

    fn publishes_lane(&self, change: &SessionPeerLaneChanged) -> bool {
        matches!(self, Self::Lane(_, expected, _) if expected == change)
    }

    fn conflicts(
        &self,
        peer: &tau_proto::SessionId,
        scope: &Scope<'_>,
        current: Option<u64>,
    ) -> bool {
        let (p, existing) = match self {
            Self::Lookup(_, Operation::Inspect, ..) => return false,
            Self::Lookup(p, Operation::Assign(actor, ..), ..) => (p, Scope::Lane(actor.as_ref())),
            Self::Lookup(p, Operation::Offer | Operation::Accept, ..) | Self::Publication(p, _) => {
                (p, Scope::Consent)
            }
            Self::Lane(p, change, _) => (p, Scope::Lane(change.lane().actor())),
        };
        if &p.peer != peer {
            return false;
        }
        match (scope, existing) {
            (Scope::Inspect, _) => false,
            // A forward of the same input can select either the exact
            // actor or the session default, but must not install both.
            (Scope::Lane(a), Scope::Lane(b)) => {
                *a == b || (current.is_some() && current == p.current)
            }
            _ => true,
        }
    }
}

/// One tool continuation, independent of which asynchronous step owns it.
pub(super) struct Controller {
    /// Local inbound occurrence, never sent to the peer.
    current: Option<u64>,
    /// Original operation and identifying inputs, retained across lookup and
    /// publication.
    display: ControlDisplay,
    /// Actual initiating canonical main.
    owner: Owner,
    /// Fresh session binding captured before I/O.
    generation: SessionGeneration,
    /// Local routes displaced if publication commits.
    displaced: Vec<Forwarding>,
    /// Exact remote session selected by the caller.
    peer: tau_proto::SessionId,
    /// Original tool continuation.
    call: (ToolCallId, ToolName, tau_proto::ToolType),
}

/// Exact committed member and its live load, independent of bridge routing.
#[derive(Eq, PartialEq)]
pub(super) struct Owner {
    pub(super) member: RouteMember,
    pub(super) incarnation: u64,
}

#[derive(Eq, PartialEq)]
pub(super) enum Operation {
    Offer,
    Accept,
    Inspect,
    /// Resolve one remote sender before authorizing a specific local worker.
    Assign(
        Option<AgentId>,
        RouteMember,
        u64,
        tau_proto::channel_route::RoutePurpose,
    ),
}

enum LookupOutcome {
    Publish(SessionPeerConsentChanged),
    Respond(CborValue),
    Lane(SessionPeerLaneChanged, u64),
}

impl Harness {
    fn take_peer_control(&mut self, matches: impl Fn(&Pending) -> bool) -> Option<Pending> {
        let controls = &mut self.peer_messaging.consent_controls;
        let index = controls.iter().position(matches)?;
        Some(controls.swap_remove(index))
    }

    fn check_peer_control(
        &self,
        peer: &tau_proto::SessionId,
        scope: Scope<'_>,
        current: Option<u64>,
    ) -> Result<(), &'static str> {
        let controls = &self.peer_messaging.consent_controls;
        if controls.len() >= MAX_PEER_CONTROLS {
            return Err("too many peer controls in progress");
        }
        if controls.iter().any(|p| p.conflicts(peer, &scope, current)) {
            return Err("a conflicting peer control is in progress");
        }
        Ok(())
    }

    /// Even a denial must revalidate its target at publication, but only
    /// forwarding lanes need a live target after commit.
    pub(super) fn has_peer_lane_obligation(&self, id: &AgentId) -> bool {
        self.peer_lanes()
            .iter()
            .any(|lane| !lane.denied() && &lane.assignment.target.agent == id)
            || self
                .peer_messaging
                .consent_controls
                .iter()
                .any(|pending| match pending {
                    Pending::Lookup(_, Operation::Assign(_, target, ..), ..) => &target.agent == id,
                    Pending::Lane(_, SessionPeerLaneChanged::Assign(lane), _) => {
                        &lane.assignment.target.agent == id
                    }
                    _ => false,
                })
    }

    pub(super) fn peer_intents(&self) -> &[PeerConsent] {
        self.session_runtime
            .store
            .session(self.session_runtime.current_session_id.as_str())
            .map_or(&[], |s| s.peer_consents())
    }

    pub(super) fn live_consent_owner(&self, owner: &AgentId) -> Option<Owner> {
        if self.ui_runtime.shutdown_requested
            || self.session_runtime.shutdown_published
            || !self.agent_runtime.agent_registry.roster_valid
            || self.main_agent_id() != Some(owner)
            || !self.main_agent_is_eligible(owner)
        {
            return None;
        }
        let (member, incarnation) = self.peer_member(owner)?;
        Some(Owner {
            member,
            incarnation,
        })
    }

    /// Run main-only control. Revoke is local and works when the peer is down.
    pub(crate) fn session_connect_control(
        &mut self,
        caller: &AgentId,
        call: &AgentToolCall,
        name: ToolName,
    ) {
        let display = ControlDisplay::session_connect(&call.arguments);
        display.publish_progress(self, caller, call, &name);
        let result = self.start_consent_control(caller, call, name.clone(), &display);
        match result {
            Ok(Some(value)) => {
                let mut display = display.finished(None, None);
                if let CborValue::Array(intents) = &value {
                    display.stats.matches = Some(intents.len() as u64);
                }
                self.finish_harness_owned_tool_with_cbor_result(
                    caller,
                    call.id.clone(),
                    name,
                    call.tool_type,
                    value,
                    Some(display),
                );
            }
            Ok(None) => {}
            Err(reason) => self.finish_harness_owned_tool_with_display_error(
                caller,
                call.id.clone(),
                name,
                call.tool_type,
                reason.into(),
                None,
                Some(display.finished(None, Some(reason))),
            ),
        }
    }

    fn start_consent_control(
        &mut self,
        caller: &AgentId,
        call: &AgentToolCall,
        name: ToolName,
        display: &ControlDisplay,
    ) -> Result<Option<CborValue>, &'static str> {
        let owner = self
            .live_consent_owner(caller)
            .ok_or("only the available canonical main may manage peer consent")?;
        let op =
            tau_proto::cbor_text_field(&call.arguments, "operation").ok_or("operation required")?;
        let peer = tau_proto::cbor_text_field(&call.arguments, "peer");
        let generation = tau_proto::cbor_text_field(&call.arguments, "generation");
        let operation = match (op.as_str(), &peer, &generation) {
            ("list", None, None) => {
                return Ok(Some(tau_proto::json_to_cbor(&serde_json::json!(
                    self.peer_intents()
                ))));
            }
            ("list", _, _) => return Err("list takes neither peer nor generation"),
            ("inspect", Some(_), None) => Some(Operation::Inspect),
            ("offer", Some(_), None) => Some(Operation::Offer),
            ("accept", Some(_), None) => Some(Operation::Accept),
            ("inspect" | "offer" | "accept", _, _) => {
                return Err("offer, accept and inspect require peer and take no generation");
            }
            ("revoke", Some(_), Some(_)) => None,
            ("revoke", _, _) => {
                return Err("revoke requires peer and its local.generation from list");
            }
            _ => return Err("operation must be list, offer, accept, inspect or revoke"),
        };
        let peer = peer.ok_or("peer required")?;
        let peer: tau_proto::SessionId = peer
            .strip_prefix('&')
            .unwrap_or(&peer)
            .parse()
            .map_err(|_| "invalid peer session")?;
        if peer == self.session_runtime.current_session_id {
            return Err("a peer must be a different session");
        }
        let scope = if operation == Some(Operation::Inspect) {
            Scope::Inspect
        } else {
            Scope::Consent
        };
        self.check_peer_control(&peer, scope, None)?;
        let pending = Controller {
            display: display.clone(),
            current: None,
            displaced: Vec::new(),
            owner,
            generation: self.session_runtime.current_session_generation,
            peer: peer.clone(),
            call: (call.id.clone(), name, call.tool_type),
        };
        let Some(operation) = operation else {
            let local = self
                .peer_intents()
                .iter()
                .find(|c| {
                    c.local.peer.session == peer
                        && Some(c.local.generation.to_string()) == generation
                })
                .ok_or("unknown local offer generation for peer; use local.generation from list")?
                .local
                .clone();
            self.publish_peer_consent(
                pending,
                SessionPeerConsentChanged {
                    offer: local,
                    decision: PeerDecision::Revoke,
                },
            );
            return Ok(None);
        };
        self.query_peer_control(pending, operation)?;
        Ok(None)
    }

    fn query_peer_control(
        &mut self,
        pending: Controller,
        operation: Operation,
    ) -> Result<(), &'static str> {
        let peer = pending.peer.clone();
        let local = PeerEndpoint {
            session: self.session_runtime.current_session_id.clone(),
            main: pending.owner.member.clone(),
        };
        let (lane, worker) = match &operation {
            Operation::Assign(Some(source), ..) => {
                let lookup = PeerLaneOperation::Member(source.clone());
                match self.current_peer_consent(&peer) {
                    Some(grant) if &grant.local.peer.main.agent == source => (
                        Some(Box::new(PeerLaneQuery {
                            grant: grant.clone(),
                            operation: lookup,
                        })),
                        None,
                    ),
                    _ => (None, Some(lookup)),
                }
            }
            _ => (None, None),
        };
        let request = tau_proto::ObservationId::random();
        let permit = PeerIoPermit::outbound().ok_or("peer I/O busy")?;
        let tx = self.runtime_io.tx.clone();
        let policy = self.peer_access(PeerDirections::Either);
        let cancel = Arc::new(AtomicBool::new(false));
        self.peer_messaging.consent_controls.push(Pending::Lookup(
            pending,
            operation,
            request,
            cancel.clone(),
        ));
        std::thread::spawn(move || {
            let _permit = permit;
            let result = super::peer_consent_io::query(
                &peer,
                PeerConsentProbe {
                    directions: None,
                    worker,
                    request,
                    counterparty: local,
                    lane,
                },
                &policy,
                &cancel,
            );
            let _ = tx.send(HarnessEvent::Command(HarnessCommand::PeerConsentObserved(
                request,
                Box::new(result),
            )));
        });
        Ok(())
    }

    fn pending_consent_live(&self, p: &Controller) -> bool {
        p.generation == self.session_runtime.current_session_generation
            && self.live_consent_owner(&p.owner.member.agent).as_ref() == Some(&p.owner)
            && self.live_route_control_owner(&p.call.0) == Some(&p.owner.member.agent)
    }

    /// Resume a content-free lookup only for its original tool incarnation.
    pub(super) fn peer_consent_observed(
        &mut self,
        id: tau_proto::ObservationId,
        result: Result<PeerConsentSnapshot, &'static str>,
    ) {
        let Some(Pending::Lookup(p, operation, ..)) = self.take_peer_control(
            |pending| matches!(pending, Pending::Lookup(_, _, request, _) if *request == id),
        ) else {
            return;
        };
        if !self.pending_consent_live(&p) {
            self.resolve_peer_control(p, Err("caller unavailable"));
            return;
        }
        let outcome = result.and_then(|snapshot| self.plan_peer_consent(&p, operation, snapshot));
        match outcome {
            Ok(LookupOutcome::Publish(change)) => self.publish_peer_consent(p, change),
            Ok(LookupOutcome::Lane(change, load)) => self.publish_peer_lane(p, change, Some(load)),
            Ok(LookupOutcome::Respond(value)) => self.resolve_peer_control(p, Ok(value)),
            Err(reason) => self.resolve_peer_control(p, Err(reason)),
        }
    }

    fn plan_peer_consent(
        &self,
        p: &Controller,
        operation: Operation,
        snapshot: PeerConsentSnapshot,
    ) -> Result<LookupOutcome, &'static str> {
        let remote = snapshot
            .endpoint
            .filter(|e| e.session == p.peer)
            .ok_or("peer is unavailable")?;
        let owner = PeerEndpoint {
            session: self.session_runtime.current_session_id.clone(),
            main: p.owner.member.clone(),
        };
        let previous = self
            .peer_intents()
            .iter()
            .find(|c| c.local.peer.session == p.peer);
        let remote_consent = snapshot
            .consent
            .filter(|c| c.local.owner == remote && c.local.peer == owner);
        if let Operation::Assign(source, target, load, purpose) = operation {
            return self.plan_peer_lane(
                p,
                previous,
                remote_consent.as_ref(),
                remote.main,
                snapshot.member,
                source,
                target,
                load,
                purpose,
            );
        }
        if operation == Operation::Inspect {
            return Ok(LookupOutcome::Respond(tau_proto::json_to_cbor(
                &serde_json::json!({
                    "local": previous, "remote": remote_consent, "connected": previous.zip(remote_consent.as_ref()).is_some_and(|(a,b)| a.matches_remote(b))
                }),
            )));
        }
        if previous.is_some_and(|c| c.local.owner != owner || c.local.peer != remote) {
            return Err("peer identity changed; revoke the previous offer first");
        }
        let offer = previous.map_or_else(
            || PeerOffer {
                owner,
                peer: remote,
                generation: tau_proto::ObservationId::random(),
            },
            |c| c.local.clone(),
        );
        let decision = if operation == Operation::Offer {
            PeerDecision::Offer
        } else {
            let remote = remote_consent.ok_or("no matching remote offer")?;
            if remote.accepted.is_some_and(|id| id != offer.generation) {
                return Err("remote acceptance names a different local offer");
            }
            PeerDecision::Accept(remote.local.generation)
        };
        if let Some(previous) = previous {
            if decision == PeerDecision::Offer
                || previous
                    .accepted
                    .is_some_and(|id| decision == PeerDecision::Accept(id))
            {
                return Ok(LookupOutcome::Respond(local_result(Some(previous))));
            }
            if previous.accepted.is_some() {
                return Err("revoke the previous acceptance first");
            }
        }
        Ok(LookupOutcome::Publish(SessionPeerConsentChanged {
            offer,
            decision,
        }))
    }

    fn publish_peer_consent(&mut self, mut p: Controller, change: SessionPeerConsentChanged) {
        if change.decision == PeerDecision::Revoke {
            p.displaced = self
                .peer_lanes()
                .iter()
                .filter(|l| !l.denied() && l.peer == p.peer)
                .map(Forwarding::peer)
                .collect();
        }
        self.peer_messaging
            .consent_controls
            .push(Pending::Publication(p, change.clone()));
        self.publish_event(
            Some(super::harness_connection_id()),
            Event::SessionPeerConsentChanged(Box::new(change)),
        );
    }

    /// Verify the tool continuation again at the ordinary publication cut.
    pub(super) fn admit_peer_consent(&self, change: &SessionPeerConsentChanged) -> bool {
        let Some(Pending::Publication(p, _)) = self
            .peer_messaging
            .consent_controls
            .iter()
            .find(|pending| pending.publishes_consent(change))
        else {
            return false;
        };
        self.pending_consent_live(p)
    }

    /// Report only an actual local fold; publishing never transmits peer data.
    pub(super) fn finish_peer_consent(
        &mut self,
        change: &SessionPeerConsentChanged,
        admitted: bool,
    ) {
        let Some(Pending::Publication(p, _)) =
            self.take_peer_control(|pending| pending.publishes_consent(change))
        else {
            return;
        };
        let actual = self
            .peer_intents()
            .iter()
            .find(|c| c.local.peer.session == change.offer.peer.session);
        let committed = admitted
            && match change.decision {
                PeerDecision::Revoke => actual.is_none(),
                PeerDecision::Offer => {
                    actual.is_some_and(|c| c.local == change.offer && c.accepted.is_none())
                }
                PeerDecision::Accept(id) => {
                    actual.is_some_and(|c| c.local == change.offer && c.accepted == Some(id))
                }
            };
        if committed && !p.displaced.is_empty() {
            self.notify_revoked_routes(p.displaced, p.call, local_result(actual), p.display);
            return;
        }
        let result = committed
            .then(|| local_result(actual))
            .ok_or("peer consent was not committed");
        self.resolve_peer_control(p, result);
    }

    fn resolve_peer_control(&mut self, p: Controller, result: Result<CborValue, &'static str>) {
        if self.session_runtime.current_session_generation != p.generation
            || self.live_route_control_owner(&p.call.0) != Some(&p.owner.member.agent)
        {
            return;
        }
        let (call, name, ty) = p.call;
        match result {
            Ok(value) => self.finish_harness_owned_tool_with_cbor_result(
                &p.owner.member.agent,
                call,
                name,
                ty,
                value,
                Some(p.display.finished(None, None)),
            ),
            Err(reason) => self.finish_harness_owned_tool_with_display_error(
                &p.owner.member.agent,
                call,
                name,
                ty,
                reason.into(),
                None,
                Some(p.display.finished(None, Some(reason))),
            ),
        }
    }
}

fn local_result(value: Option<&PeerConsent>) -> CborValue {
    tau_proto::json_to_cbor(&serde_json::json!({"local":value}))
}
