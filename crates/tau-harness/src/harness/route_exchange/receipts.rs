//! Publish only guidance derived from authenticated peer metadata. These
//! continuations can acknowledge control; they cannot resume a message send.
use std::time::Instant;

use super::*;
use crate::harness::{PendingExternalReceiveAck, PendingPeerReceiveCompletion, subagents_tool};

pub(crate) struct ControlReceipt {
    /// Exact originating request, worker pair and A-side grant.
    pub key: PeerRouteKey,
    /// Remote-main request or original-worker outcome.
    phase: RoutePhase,
    /// Actual local target load and owner load at acceptance.
    parties: [(RouteMember, u64); 2],
    /// Optional incoming nudge awaiting acceptance on its original socket.
    ack: Option<(ConnectionId, ObservationId)>,
}
impl ControlReceipt {
    pub(in crate::harness) fn live(&self, h: &Harness) -> bool {
        self.parties
            .iter()
            .all(|p| h.peer_member(&p.0.agent).as_ref() == Some(p))
            && self
                .ack
                .as_ref()
                .is_none_or(|(id, _)| h.peer_messaging.external_message_peers.contains(id))
            && match self.phase {
                RoutePhase::Request => {
                    h.local_route_endpoint().as_ref() == Some(&self.key.destination)
                }
                RoutePhase::Decision => h.origin_route(&self.key).is_some(),
            }
    }
}
impl Harness {
    pub(super) fn admit_remote_route_request(
        &mut self,
        key: PeerRouteKey,
        ack: Option<(ConnectionId, ObservationId)>,
    ) -> Result<Option<RouteDisposition>, &'static str> {
        let d = self.peer_route_status(&key, RoutePhase::Decision);
        if d != RouteDisposition::Unavailable {
            return Ok(Some(d));
        }
        if self.reciprocal_request(&key).is_some() {
            return Err("stale reciprocal decision");
        }
        let r = RouteRequest {
            id: ObservationId::random(),
            owner: key.destination.main.clone(),
            worker: key.target.clone(),
            destination: RouteRequestDestination::Peer {
                peer: key.origin.clone(),
                target: key.author.clone(),
                prior: None,
                parent: Some(Box::new(key.clone())),
            },
        };
        if !self.peer_request_admissible(&r) {
            return Err("reciprocal route unavailable");
        }
        let body = format!(
            "@{} in &{} granted a route between @{} and @{}. Approve the reciprocal route with route assign(request={}, purpose=…), or reject with route reject(request={}). The first message was not delivered.",
            key.origin.main.agent,
            key.origin.session,
            key.author.agent,
            key.target.agent,
            r.id,
            r.id
        );
        let sender = key.origin.main.agent.clone();
        let session = Some(key.origin.session.clone());
        let to = r.owner.agent.clone();
        self.publish_peer_receipt(
            key,
            RoutePhase::Request,
            ack,
            (sender, session, to),
            RouteRequestReceipt::Requested { request: r },
            body,
        )?;
        Ok(None)
    }
    pub(super) fn deliver_final_peer_decision(
        &mut self,
        key: PeerRouteKey,
        d: RouteDisposition,
        ack: Option<(ConnectionId, ObservationId)>,
    ) -> Result<Option<RouteDisposition>, &'static str> {
        let r = self
            .origin_route(&key)
            .ok_or("original grant unavailable")?;
        if self.request_decided(&r) {
            return Ok(Some(RouteDisposition::Notified));
        }
        let g = match d {
            RouteDisposition::Granted(id) => Some(id),
            RouteDisposition::Rejected => None,
            _ => return Err("no terminal peer decision"),
        };
        let decision = if g.is_some() {
            "granted the reciprocal route. You can retry the message now"
        } else {
            "rejected the reciprocal route. You can retry with a new request"
        };
        let body = format!(
            "@{} in &{} {decision}. Your original message was not delivered.",
            key.destination.main.agent, key.destination.session
        );
        let sender = r.owner.agent.clone();
        let to = r.worker.agent.clone();
        let receipt = RouteRequestReceipt::PeerDecision {
            request: r.id,
            owner: r.owner,
            worker: r.worker,
            grant: key.grant,
            remote_grant: g,
        };
        self.publish_peer_receipt(
            key,
            RoutePhase::Decision,
            ack,
            (sender, None, to),
            receipt,
            body,
        )?;
        Ok(None)
    }
    fn publish_peer_receipt(
        &mut self,
        key: PeerRouteKey,
        phase: RoutePhase,
        ack: Option<(ConnectionId, ObservationId)>,
        (sender, session, to): (AgentId, Option<SessionId>, AgentId),
        receipt: RouteRequestReceipt,
        body: String,
    ) -> Result<(), &'static str> {
        let (main, worker) = match phase {
            RoutePhase::Request => (&key.destination.main, &key.target),
            RoutePhase::Decision => (&key.origin.main, &key.author),
        };
        let parties = [
            self.peer_member(&main.agent)
                .filter(|p| p.0 == *main)
                .ok_or("original main unavailable")?,
            self.peer_member(&worker.agent)
                .filter(|p| p.0 == *worker)
                .ok_or("original worker unavailable")?,
        ];
        let msg = tau_proto::AgentMessageReceived {
            message_id: subagents_tool::next_agent_message_id(&sender),
            sender_id: sender,
            sender_session_id: session,
            recipient_id: to.clone(),
            delivery_delay: None,
            cli_origin: None,
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            peer_review: None,
            intended_recipient: None,
            route_request: Some(Box::new(receipt)),
            message: body.into(),
        };
        let pending = &self.peer_messaging.pending_external_receive_acks;
        if pending.len()>=subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS || pending.values().any(|p|matches!(&p.completion,PendingPeerReceiveCompletion::PeerRouteControl(c) if c.key==key && c.phase==phase)){return Err("route receipt queue busy");}
        let t = self
            .admit_peer_input(
                &to,
                subagents_tool::external_agent_message_admission_bytes(&msg),
            )
            .map_err(|_| "route input unavailable")?;
        self.peer_messaging.pending_external_receive_acks.insert(
            msg.message_id.clone(),
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient_id: to.clone(),
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(to),
                expected_receive: msg.clone(),
                canceled: false,
                started: false,
                rate_admitted_at: t,
                completion: PendingPeerReceiveCompletion::PeerRouteControl(Box::new(
                    ControlReceipt {
                        key,
                        phase,
                        parties,
                        ack,
                    },
                )),
            },
        );
        self.publish_agent_receive_at(msg, Instant::now());
        Ok(())
    }
    pub(in crate::harness) fn finish_control_receipt(&mut self, c: ControlReceipt, ok: bool) {
        if !ok && c.phase == RoutePhase::Decision {
            self.report_missing_final_receipt(&c.key, "receipt did not commit");
        }
        if let Some((client, nonce)) = c.ack {
            let d = if !ok {
                RouteDisposition::Unavailable
            } else if c.phase == RoutePhase::Request {
                RouteDisposition::Pending
            } else {
                RouteDisposition::Notified
            };
            self.route_reply(&client, nonce, d);
        }
    }
}
