//! One protected local receipt per request or decision. Completion consumes
//! only the foreground tool; no continuation can dispatch the attempted send.
use super::*;
use crate::harness::subagents_tool;

pub(crate) struct RequestCompletion {
    /// Actor whose foreground operation awaits publication.
    pub caller: AgentId,
    /// Original call identity and model-visible name.
    pub call: (ToolCallId, ToolName, tau_proto::ToolType),
    /// Return the request-specific send refusal after publication.
    pub refused: Option<String>,
    /// Actual main/worker creations and runtime loads at publication start.
    pub parties: [(RouteMember, u64); 2],
}

impl Harness {
    pub(in crate::harness) fn publish_request_receipt(
        &mut self,
        request: &RouteRequest,
        rejected: bool,
        body: String,
        caller: &AgentId,
        call: (ToolCallId, ToolName, tau_proto::ToolType),
    ) -> Result<(), String> {
        let (sender, recipient, receipt, refused) = if rejected {
            (
                &request.owner,
                &request.worker,
                RouteRequestReceipt::Decided {
                    request: request.id,
                    owner: request.owner.clone(),
                    worker: request.worker.clone(),
                    granted: None,
                },
                None,
            )
        } else {
            (
                &request.worker,
                &request.owner,
                RouteRequestReceipt::Requested {
                    request: request.clone(),
                },
                Some(format!(
                    "Message not delivered. @{} was notified to approve or reject the route request. You’ll be informed when it’s granted or rejected, and you can retry then.",
                    request.owner.agent
                )),
            )
        };
        let main = self
            .peer_member(&request.owner.agent)
            .filter(|p| p.0 == request.owner)
            .ok_or("original main unavailable")?;
        let worker = self
            .peer_member(&request.worker.agent)
            .filter(|p| p.0 == request.worker)
            .ok_or("original worker unavailable")?;
        let received = tau_proto::AgentMessageReceived {
            delivery_delay: None,
            message_id: subagents_tool::next_agent_message_id(&sender.agent),
            sender_id: sender.agent.clone(),
            sender_session_id: None,
            cli_origin: None,
            recipient_id: recipient.agent.clone(),
            kind: tau_proto::AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            peer_review: None,
            route_request: Some(Box::new(receipt)),
            message: body.into(),
        };
        let pending = &self.peer_messaging.pending_external_receive_acks;
        if pending.len() >= subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS
            || pending
                .values()
                .any(|p| match p.expected_receive.route_request.as_deref() {
                    Some(RouteRequestReceipt::Requested { request: r }) => {
                        r.owner == request.owner
                            && r.worker == request.worker
                            && r.destination == request.destination
                    }
                    Some(RouteRequestReceipt::Decided { request: id, .. }) => *id == request.id,
                    None => false,
                })
        {
            return Err("route request receipt is busy; retry later".into());
        }
        let rate_admitted_at = self.admit_peer_input(
            &recipient.agent,
            subagents_tool::external_agent_message_admission_bytes(&received),
        )?;
        self.peer_messaging.pending_external_receive_acks.insert(
            received.message_id.clone(),
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient_id: recipient.agent.clone(),
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(recipient.agent.clone()),
                expected_receive: received.clone(),
                canceled: false,
                started: false,
                rate_admitted_at,
                completion: PendingPeerReceiveCompletion::RouteRequest(Box::new(
                    RequestCompletion {
                        caller: caller.clone(),
                        call,
                        refused,
                        parties: [main, worker],
                    },
                )),
            },
        );
        self.publish_agent_receive_at(received, Instant::now());
        Ok(())
    }
    pub(in crate::harness) fn finish_request_receipt(
        &mut self,
        n: RequestCompletion,
        error: Option<&str>,
    ) {
        if self.tool_routing.tool_runtime.tool_agents.get(&n.call.0) != Some(&n.caller) {
            return;
        }
        let (call, name, ty) = n.call;
        if let Some(error) = error
            .map(|s| format!("Route notification failed: {s}"))
            .or(n.refused)
        {
            self.finish_harness_owned_tool_with_error(&n.caller, call, name, ty, error, None);
        } else {
            self.finish_harness_owned_tool_with_cbor_result(
                &n.caller,
                call,
                name,
                ty,
                CborValue::Text("rejected; requester notified".into()),
                None,
            );
        }
    }
}
