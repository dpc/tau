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
        self.route_request_receipts()
            .any(|r| matches!(r,RouteRequestReceipt::Decided{request,..} if *request==id))
    }
}
impl AgentTree {
    pub(super) fn valid_route_request_receipt(&self, m: &AgentMessageReceived) -> bool {
        let Some(receipt) = m.route_request.as_deref() else {
            return true;
        };
        if m.sender_session_id.is_some()
            || m.cli_origin.is_some()
            || m.peer_review.is_some()
            || m.sender_id == m.recipient_id
            || m.message.body().trim().is_empty()
        {
            return false;
        }
        match receipt {
            RouteRequestReceipt::Requested { request: r } => {
                let RouteRequestDestination::Native { resource, .. } = &r.destination;
                m.kind == AgentMessageKind::Message
                    && r.owner.agent == resource.ordinary
                    && r.owner.agent == m.recipient_id
                    && r.worker.agent == m.sender_id
                    && self.route_request(r.id).is_none()
            }
            RouteRequestReceipt::Decided {
                request,
                owner,
                worker,
                granted,
            } => {
                owner.agent == m.sender_id
                    && worker.agent == m.recipient_id
                    && m.kind
                        == granted
                            .map_or(AgentMessageKind::Message, AgentMessageKind::RouteAssignment)
                    && !self.route_request_decided(*request)
            }
        }
    }
}
