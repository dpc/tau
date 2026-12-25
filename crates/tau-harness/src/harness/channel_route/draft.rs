//! One protected local unsent draft. Completion consumes
//! only the foreground tool; no continuation can dispatch the attempted send.

use tau_proto::ExternalAgentMessageRecipient;

use super::*;
use crate::harness::subagents_tool;

/// Foreground send waiting on publication to the local main.
pub(crate) struct DraftCompletion {
    /// Actor whose foreground operation awaits publication.
    pub caller: AgentId,
    /// Original call identity and model-visible name.
    pub call: (ToolCallId, ToolName, tau_proto::ToolType),
    /// Return the send refusal after publication.
    pub refused: String,
    /// Actual main/worker creations and runtime loads at publication start.
    pub parties: [(RouteMember, u64); 2],
    /// Exact live offer for a native draft; absent for peer reports.
    pub native: Option<(ConnectionId, tau_proto::ObservationId)>,
    /// Compact summary of the attempted message.
    display: Option<tau_proto::ToolUseState>,
}

impl Harness {
    pub(super) fn report_native_draft(
        &mut self,
        (owner, worker): (RouteMember, RouteMember),
        native: (ConnectionId, tau_proto::ObservationId),
        locator: &RouteLocator,
        attempted: String,
        call: (ToolCallId, ToolName, tau_proto::ToolType),
        display: Option<tau_proto::ToolUseState>,
    ) -> Result<(), String> {
        if attempted.len() > 64 * 1024 {
            return Err("Message not sent. Local draft exceeds 64 KiB.".into());
        }
        let main = self
            .peer_member(&owner.agent)
            .filter(|p| p.0 == owner)
            .ok_or("main unavailable")?;
        let caller = worker.agent.clone();
        let worker = self
            .peer_member(&caller)
            .filter(|p| p.0 == worker)
            .ok_or("worker unavailable")?;
        let locator = locator.message_address();
        let body = format!(
            "Unsent draft for {locator}. Nothing was posted. To delegate future messages, use route forward with source {locator}, target {caller} and a purpose. This will not send the draft.\n\n{attempted}"
        );
        let refused = format!(
            "Message not sent. Only your local main @{} received the draft. A route change will not post it. Send again only after delegation.",
            owner.agent
        );
        self.publish_route_report(
            DraftCompletion {
                caller,
                call,
                refused,
                parties: [main, worker],
                native: Some(native),
                display,
            },
            body,
        )
    }

    /// An unauthorized worker send is a local message, not a saved request or
    /// a remote probe.
    pub(in crate::harness) fn report_unsent_peer_message(
        &mut self,
        request: &tau_proto::ExternalAgentMessageRequest,
        call: (ToolCallId, ToolName, tau_proto::ToolType),
        display: tau_proto::ToolUseState,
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
        let target = match &request.recipient {
            ExternalAgentMessageRecipient::BareEntrypoint => None,
            ExternalAgentMessageRecipient::Exact(target) => Some(target),
        };
        for lane in self
            .peer_lanes()
            .iter()
            .filter(|l| l.peer == *peer && l.actor() == target)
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
        let (address, operation, scope_hint) = match target {
            Some(target) => (format!("&{peer}/@{target}"), "forward or deny", ""),
            None => (
                format!("&{peer}"),
                "forward",
                " This also forwards unmatched incoming messages from that session.",
            ),
        };
        let body = format!(
            "My message to {address} was not authorized and was not sent. You can relay it yourself or use route {operation} with source {address}, target {caller} and a purpose.{scope_hint} Original message:\n\n{}",
            request.message.body()
        );
        let refused = format!(
            "Not authorized; message not sent. @{owner} received your attempt and can relay it or grant the route. If the route changes, you’ll get a route-change note. Send again only if granted."
        );
        self.publish_route_report(
            DraftCompletion {
                caller: caller.clone(),
                call,
                refused,
                native: None,
                display: Some(display),
                parties: [main, worker],
            },
            body,
        )
    }

    fn publish_route_report(
        &mut self,
        completion: DraftCompletion,
        body: String,
    ) -> Result<(), String> {
        let [main, worker] = &completion.parties;
        let (sender, recipient) = (&worker.0, &main.0);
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
            route_request: None,
            message: body.into(),
        };
        let pending = &self.peer_messaging.pending_external_receive_acks;
        if pending.len() >= subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS {
            return Err("draft delivery is busy; retry later".into());
        }
        let rate_admitted_at = self.admit_peer_input(
            &recipient.agent,
            subagents_tool::external_agent_message_admission_bytes(&received),
        )?;
        self.peer_messaging.pending_external_receive_acks.insert(
            received.message_id.clone(),
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(recipient.agent.clone()),
                expected_receive: received.clone(),
                canceled: false,
                started: false,
                rate_admitted_at,
                completion: PendingPeerReceiveCompletion::Draft(Box::new(completion)),
            },
        );
        self.publish_agent_receive_at(received, Instant::now());
        Ok(())
    }
    pub(in crate::harness) fn finish_draft(&mut self, n: DraftCompletion, error: Option<&str>) {
        if self.live_message_call_owner(&n.call.0) != Some(&n.caller)
            || self.has_deferred_tool_cancellation(&n.caller, &n.call.0)
        {
            return;
        }
        let (call, name, ty) = n.call;
        let error = error.map_or(n.refused, |s| {
            format!("Message not sent. Local draft delivery failed: {s}")
        });
        self.finish_harness_owned_tool_with_display_error(
            &n.caller,
            call,
            name,
            ty,
            error,
            None,
            super::outbound::outbound_error_display(n.display),
        );
    }
}
