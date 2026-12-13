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
        let (receipt, refused) = if rejected {
            (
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
        let busy = self
            .peer_messaging
            .pending_external_receive_acks
            .values()
            .any(|p| match p.expected_receive.route_request.as_deref() {
                Some(RouteRequestReceipt::Requested { request: r }) => {
                    r.owner == request.owner
                        && r.worker == request.worker
                        && r.destination == request.destination
                }
                Some(RouteRequestReceipt::Decided { request: id, .. }) => *id == request.id,
                _ => false,
            });
        if busy {
            return Err("route request receipt is busy; retry later".into());
        }
        self.publish_route_report(
            RequestCompletion {
                caller: caller.clone(),
                call,
                refused,
                parties: [main, worker],
            },
            body,
            Some(receipt),
        )
    }

    /// A refused exact send is a local message, not a saved request or a remote
    /// probe.
    pub(in crate::harness) fn report_unsent_peer_message(
        &mut self,
        request: &tau_proto::ExternalAgentMessageRequest,
        target: &AgentId,
        call: (ToolCallId, ToolName, tau_proto::ToolType),
    ) -> Result<(), String> {
        let caller = &request.sender_id;
        let peer = &request.recipient_session_id;
        let owner = self.main_agent_id().ok_or("main unavailable")?;
        if owner == caller
            || peer == &self.session_runtime.current_session_id
            || self.live_consent_owner(owner).is_none()
            || !self.exposes_peer_message(owner)
            || !self.exposes_peer_message(caller)
        {
            return Err("no current peer grant for this sender and destination".into());
        }
        let main = self.peer_member(owner).ok_or("main unavailable")?;
        let worker = self.peer_member(caller).ok_or("worker unavailable")?;
        for lane in self
            .peer_lanes()
            .iter()
            .filter(|l| l.peer == *peer && l.actor() == Some(target))
        {
            if lane.denies_worker(caller) {
                return Err("Your main denied this route. Message not sent.".into());
            }
            if !lane.denied() && lane.assignment.target.agent == *caller {
                return Err(
                    "Existing peer rule is inactive or conflicts with this send. Message not sent."
                        .into(),
                );
            }
        }
        let body = format!(
            "My message to &{peer}/@{target} was not authorized and was not sent. Use route forward or deny with source &{peer}/@{target}, target {caller} and a purpose. Original message:\n\n{}",
            request.message.body()
        );
        let refused = format!(
            "Not authorized; message not sent. @{owner} received your attempt and must forward or deny the route. You’ll get a route-change note. Send again only if granted."
        );
        self.publish_route_report(
            RequestCompletion {
                caller: caller.clone(),
                call,
                refused: Some(refused),
                parties: [main, worker],
            },
            body,
            None,
        )
    }

    fn publish_route_report(
        &mut self,
        completion: RequestCompletion,
        body: String,
        receipt: Option<RouteRequestReceipt>,
    ) -> Result<(), String> {
        let [main, worker] = &completion.parties;
        let (sender, recipient) = if completion.refused.is_some() {
            (&worker.0, &main.0)
        } else {
            (&main.0, &worker.0)
        };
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
            peer_address: None,
            intended_recipient: None,
            route_request: receipt.map(Box::new),
            message: body.into(),
        };
        let pending = &self.peer_messaging.pending_external_receive_acks;
        if pending.len() >= subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS {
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
                completion: PendingPeerReceiveCompletion::RouteRequest(Box::new(completion)),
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
        if self.live_message_call_owner(&n.call.0) != Some(&n.caller) {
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
