//! Inspect accepted route-request receipts, including inputs that have not
//! yet materialized on a provider branch. The journal retains only what the
//! deciding main and the requesting worker actually received.
use tau_proto::channel_route::{RouteRequest, RouteRequestDestination, RouteRequestReceipt};

use super::*;

impl AgentTree {
    fn route_request_receipts(&self) -> impl Iterator<Item = &RouteRequestReceipt> {
        self.all_entries()
            .chain(
                self.pending_context_inputs
                    .iter()
                    .filter_map(|p| p.entry.context()),
            )
            .chain(
                self.pending_inference_inputs
                    .iter()
                    .map(|p| p.entry.as_ref()),
            )
            .filter_map(|e| match e {
                AgentEntry::AgentMessage {
                    direction: AgentMessageDirection::Inbound,
                    route_request: Some(r),
                    ..
                } => Some(r.as_ref()),
                _ => None,
            })
    }
    /// Find the deciding main's accepted original request by immutable
    /// occurrence.
    pub fn route_request(&self, id: tau_proto::ObservationId) -> Option<&RouteRequest> {
        self.route_requests().find(|r| r.id == id)
    }
    /// Iterate requests delivered to this main, never reconstructing an
    /// outbound send.
    pub fn route_requests(&self) -> impl Iterator<Item = &RouteRequest> {
        self.route_request_receipts().filter_map(|r| match r {
            RouteRequestReceipt::Requested { request } => Some(request),
            _ => None,
        })
    }
    /// Whether this worker already received a grant or rejection for one
    /// request.
    pub fn route_request_decided(&self, id: tau_proto::ObservationId) -> bool {
        self.route_request_decision(id).is_some()
    }
    /// Return a request's recorded grant generation or explicit rejection.
    pub fn route_request_decision(
        &self,
        id: tau_proto::ObservationId,
    ) -> Option<Option<tau_proto::ObservationId>> {
        self.route_request_receipts().find_map(|r| match r {
            RouteRequestReceipt::Decided {
                request, granted, ..
            } if *request == id => Some(*granted),
            RouteRequestReceipt::PeerDecision {
                request,
                remote_grant,
                ..
            } if *request == id => Some(*remote_grant),
            _ => None,
        })
    }
}
impl AgentTree {
    pub(super) fn valid_route_request_receipt(&self, m: &AgentMessageReceived) -> bool {
        let Some(receipt) = m.route_request.as_deref() else {
            return true;
        };
        if m.cli_origin.is_some()
            || m.peer_review.is_some()
            || (m.sender_session_id.is_none() && m.sender_id == m.recipient_id)
            || m.message.body().trim().is_empty()
        {
            return false;
        }
        match receipt {
            RouteRequestReceipt::Requested { request: r } => {
                let source_ok = match &r.destination {
                    RouteRequestDestination::Native { resource, .. } => {
                        m.sender_session_id.is_none()
                            && r.owner.agent == resource.ordinary
                            && r.worker.agent == m.sender_id
                    }
                    RouteRequestDestination::Peer {
                        peer,
                        target,
                        parent,
                        ..
                    } => {
                        if let Some(k) = parent {
                            k.origin == *peer
                                && k.author == *target
                                && k.target == r.worker
                                && k.destination.main == r.owner
                                && m.sender_session_id.as_ref() == Some(&peer.session)
                                && m.sender_id == peer.main.agent
                        } else {
                            m.sender_session_id.is_none() && r.worker.agent == m.sender_id
                        }
                    }
                };
                source_ok
                    && m.kind == AgentMessageKind::Message
                    && r.worker.agent != r.owner.agent
                    && r.owner.agent == m.recipient_id
                    && self.route_request(r.id).is_none()
            }
            RouteRequestReceipt::Decided {
                request,
                owner,
                worker,
                granted,
            } => {
                m.sender_session_id.is_none()
                    && owner.agent == m.sender_id
                    && worker.agent == m.recipient_id
                    && m.kind
                        == granted
                            .map_or(AgentMessageKind::Message, AgentMessageKind::RouteAssignment)
                    && !self.route_request_decided(*request)
            }
            RouteRequestReceipt::PeerDecision {
                request,
                owner,
                worker,
                ..
            } => {
                m.sender_session_id.is_none()
                    && m.kind == AgentMessageKind::Message
                    && owner.agent == m.sender_id
                    && worker.agent == m.recipient_id
                    && !self.route_request_decided(*request)
            }
        }
    }
}
