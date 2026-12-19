//! One-shot forwarding shares the original CLI socket, not route policy.
use std::time::Duration;

use tau_core::{AgentEntry, AgentMessageDirection};
use tau_proto::{AgentMessageKind, AgentMessageReceived, CliMessageOrigin};

use super::*;
use crate::harness::subagents_tool;

pub(super) fn is_cli_source(address: &str) -> bool {
    address.starts_with("!cli-") && !address.contains('/')
}

/// Live authority held through worker receive interception.
pub(crate) struct CliForward {
    /// Canonical main incarnation issuing the call.
    owner: RouteEndpoint,
    /// Loaded local worker selected by main.
    worker: RouteEndpoint,
    /// Original socket capability, never a persistent route.
    address: String,
    /// Consumed occurrence in main's journal.
    seq: u64,
    /// Original model or exec child tool.
    call: (ToolCallId, ToolName, tau_proto::ToolType),
    /// Display omits the raw address.
    display: ControlDisplay,
}

impl CliForward {
    /// A competing forward, reply or disconnect can win during interception.
    pub(in crate::harness) fn is_current(&self, h: &Harness) -> bool {
        let main = &self.owner.member.agent;
        !h.ui_runtime.shutdown_requested
            && !h.session_runtime.shutdown_published
            && h.agent_runtime.agent_registry.roster_valid
            && h.main_agent_id() == Some(main)
            && h.main_agent_is_eligible(main)
            && h.live_internal_call_owner(&self.call.0, "route") == Some(main)
            && h.route_endpoint(main).as_ref() == Some(&self.owner)
            && h.route_endpoint(&self.worker.member.agent).as_ref() == Some(&self.worker)
            && h.exposes_peer_message(&self.worker.member.agent)
            && h.cli_forward_source(main, &self.address) == Some(self.seq)
    }
}

impl Harness {
    pub(super) fn start_cli_forward(
        &mut self,
        owner: RouteEndpoint,
        address: &str,
        call: &AgentToolCall,
        visible: ToolName,
        display: &ControlDisplay,
    ) -> Result<(), &'static str> {
        let target =
            tau_proto::cbor_text_field(&call.arguments, "target").ok_or("missing worker")?;
        let target = AgentId::parse_reference(target).map_err(|_| "invalid worker")?;
        let worker = self
            .route_endpoint(&target)
            .filter(|e| e.member != owner.member)
            .ok_or("exact worker is unavailable")?;
        if !self.exposes_peer_message(&target) {
            return Err("worker cannot use the message tool to reply");
        }
        let main = &owner.member.agent;
        let seq = self
            .cli_forward_source(main, address)
            .ok_or("CLI reply is not pending for this turn or already forwarded")?;
        let AgentEntry::AgentMessage {
            direction: AgentMessageDirection::Inbound,
            kind: AgentMessageKind::Message,
            cli_origin: Some(origin @ CliMessageOrigin::FinalResponse { recipient }),
            sender_id,
            message,
            ..
        } = self.current_input(main, seq)?
        else {
            return Err("original CLI request unavailable");
        };
        if recipient != address {
            return Err("CLI reply address mismatch");
        }
        let received = AgentMessageReceived {
            message_id: subagents_tool::next_agent_message_id(main),
            kind: AgentMessageKind::Message,
            sender_id: sender_id.clone(),
            recipient_id: target,
            cli_origin: Some(origin.clone()),
            message: message.clone(),
            delivery_delay: Some(Duration::ZERO),
            sender_session_id: None,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
        };
        let forward = CliForward {
            owner,
            worker,
            address: address.to_owned(),
            seq,
            call: (call.id.clone(), visible, call.tool_type),
            display: display.clone(),
        };
        self.publish_worker_receive(received, WorkerReceive::Cli(Box::new(forward)));
        Ok(())
    }

    /// Only the worker receipt commits the handoff, even if main moves on.
    pub(in crate::harness) fn finish_cli_forward(&mut self, n: CliForward, error: Option<&str>) {
        let main = &n.owner.member.agent;
        if error.is_none() {
            self.transfer_cli_reply(&n.address, main);
        }
        let (call, name, ty) = n.call;
        if self.live_internal_call_owner(&call, "route") != Some(main) {
            return;
        }
        if let Some(reason) = error {
            self.finish_harness_owned_tool_with_display_error(
                main,
                call,
                name,
                ty,
                format!("CLI request not forwarded: {reason}"),
                None,
                Some(n.display.finished(None, Some("not forwarded"))),
            );
        } else {
            self.finish_harness_owned_tool_with_cbor_result(
                main,
                call,
                name,
                ty,
                CborValue::Text("forwarded; worker will reply directly".into()),
                Some(n.display.finished(None, None)),
            );
        }
    }
}
