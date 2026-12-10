//! Deliver the main's reason for forwarding independently of the route effect.
use std::time::Duration;

use super::*;
use crate::harness::subagents_tool;

/// Original tool result and recipient fence held until the worker receipt
/// commits.
pub(crate) struct NoticeCompletion {
    /// Agent creation authorized to see the main-authored purpose.
    target: RouteMember,
    /// Main whose call should observe the receipt.
    owner: AgentId,
    /// Original live tool, never executed again.
    call: (ToolCallId, ToolName, tau_proto::ToolType),
    /// Immutable identity for notice-only retry.
    generation: tau_proto::ObservationId,
    /// Route whose peer may need a content-free decision notification.
    request: Option<tau_proto::ObservationId>,
    /// Assignment result, including native selectors when applicable.
    result: CborValue,
}

impl NoticeCompletion {
    /// Check the original worker creation again after interception.
    pub(in crate::harness) fn recipient_is_current(&self, h: &Harness) -> bool {
        h.peer_member(&self.target.agent)
            .is_some_and(|(m, _)| m == self.target)
    }
}

impl Harness {
    /// Publish only a worker receipt. The caller has already committed the
    /// assignment or has explicitly selected it for notice-only retry.
    pub(in crate::harness) fn notify_route_worker(
        &mut self,
        f: Forwarding,
        call: (ToolCallId, ToolName, tau_proto::ToolType),
    ) {
        let result = tau_proto::json_to_cbor(&f.row());
        let source = f.notice_source();
        let a = f.assignment;
        let n = NoticeCompletion {
            target: a.target.clone(),
            owner: a.issuer.agent.clone(),
            call,
            generation: a.generation,
            request: a.request,
            result,
        };
        if !n.recipient_is_current(self) {
            self.finish_route_notice(n, Some("original worker unavailable"));
            return;
        }
        if self
            .session_runtime
            .agent_store
            .agent(a.target.agent.as_str())
            .is_some_and(|t| t.has_route_notice(a.generation))
        {
            self.finish_route_notice(n, None);
            return;
        }
        let kind = tau_proto::AgentMessageKind::RouteAssignment(a.generation);
        let pending = &self.peer_messaging.pending_external_receive_acks;
        if pending.len() >= subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS
            || pending.values().any(|p| p.expected_receive.kind == kind)
        {
            self.finish_route_notice(n, Some("worker receipt queue busy"));
            return;
        }
        let mut body = format!(
            "I assigned {source} to you. Purpose: {}",
            a.purpose
                .expect("notice requires recorded purpose")
                .as_str()
        );
        let decision = a.request.and_then(|request| {
            let r = self.asked_route(&a.issuer.agent, request)?;
            match &r.destination {
                RouteRequestDestination::Peer { parent: None, .. } => {
                    body.push_str(". This is only the local grant. I’m checking the reciprocal route; wait for the decision before retrying.");
                    return None;
                }
                RouteRequestDestination::Peer { parent: Some(_), .. } => body.push_str(". The reciprocal route is granted; the requester will be notified."),
                RouteRequestDestination::Native { .. } => body.push_str(". Your route request was granted. The original message was not delivered; you can retry now."),
            }
            Some(Box::new(RouteRequestReceipt::Decided {
                request, owner: a.issuer.clone(), worker: a.target.clone(), granted: Some(a.generation)
            }))
        });
        let received = tau_proto::AgentMessageReceived {
            kind,
            message: body.into(),
            sender_id: a.issuer.agent.clone(),
            recipient_id: a.target.agent.clone(),
            message_id: subagents_tool::next_agent_message_id(&a.issuer.agent),
            delivery_delay: Some(Duration::MAX),
            sender_session_id: None,
            cli_origin: None,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            intended_recipient: None,
            route_request: decision,
            peer_review: None,
        };
        let rate_admitted_at = match self.admit_peer_input(
            &a.target.agent,
            subagents_tool::external_agent_message_admission_bytes(&received),
        ) {
            Ok(t) => t,
            Err(e) => {
                self.finish_route_notice(n, Some(&e));
                return;
            }
        };
        self.peer_messaging.pending_external_receive_acks.insert(
            received.message_id.clone(),
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient_id: a.target.agent.clone(),
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(a.target.agent.clone()),
                expected_receive: received.clone(),
                canceled: false,
                started: false,
                rate_admitted_at,
                completion: PendingPeerReceiveCompletion::RouteNotice(Box::new(n)),
            },
        );
        self.publish_agent_receive_at(received, Instant::now());
    }

    /// Settle the route tool without repeating or rolling back its effect.
    pub(in crate::harness) fn finish_route_notice(
        &mut self,
        n: NoticeCompletion,
        error: Option<&str>,
    ) {
        if error.is_none()
            && let Some(r) = n.request.and_then(|id| self.asked_route(&n.owner, id))
            && matches!(r.destination, RouteRequestDestination::Peer { .. })
            && let Err(reason) = self.reconcile_peer_route(&r)
        {
            self.emit_info_important(&format!(
                "Peer decision notification pending ({reason}). Retry route notify(request={}).",
                r.id
            ));
        }
        let (call, name, ty) = n.call;
        if self.tool_routing.tool_runtime.tool_agents.get(&call) != Some(&n.owner) {
            return;
        }
        match error {
            None => self.finish_harness_owned_tool_with_cbor_result(&n.owner, call, name, ty, n.result, None),
            Some(reason) => self.finish_harness_owned_tool_with_error(&n.owner, call, name, ty,
                format!("Route assigned; worker notice pending: {reason}. Retry route notify with generation {}.", n.generation), None),
        }
    }
}
