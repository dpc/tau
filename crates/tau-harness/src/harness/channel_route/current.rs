//! Only a retained inbound occurrence in the issuer's own journal can supply
//! the body. A worker copy is an ordinary activating receive, never a second
//! bridge acceptance or peer RPC.
use tau_core::{AgentEntry, AgentMessageDirection, PersistedAgentEventSeq};
use tau_proto::{AgentMessageId, AgentMessageKind, AgentMessageReceived};

use super::*;
use crate::harness::subagents_tool;

impl Harness {
    /// Freeze the complete selection, not the reusable locator. A live
    /// resource is valid only within its original extension incarnation.
    pub(super) fn route_origin(
        &self,
        connection: &ConnectionId,
        resource: &RouteResource,
        member: &RouteMember,
    ) -> Option<[u8; 32]> {
        if resource.ordinary != member.agent || self.main_agent_id() != Some(&member.agent) {
            return None;
        }
        let live = match resource.scope.lifetime() {
            RouteLifetime::Stable => None,
            RouteLifetime::Live { .. } => Some((
                connection,
                self.extensions.entries.get(connection)?.instance_id,
                self.extensions.channel_routes.binding?,
            )),
        };
        let identity = serde_json::to_vec(&(
            &self.session_runtime.current_session_id,
            member,
            resource,
            live,
        ))
        .ok()?;
        Some(blake3::derive_key("tau.route.origin.v1", &identity))
    }

    /// A committed stable copy retry needs no live connection. If the
    /// original address has been rebound, stop before showing it to a worker.
    fn checked_origin(
        &self,
        owner: &RouteMember,
        content: &([u8; 32], tau_proto::ContextMessage),
    ) -> Result<Option<&RouteResource>, &'static str> {
        let exact = content.1.route_locator().ok_or("missing native source")?;
        let Some((connection, resource)) = self
            .extensions
            .channel_routes
            .catalogs
            .iter()
            .find_map(|(c, cat)| Some((c, cat.resources.get(exact)?)))
        else {
            return Ok(None);
        };
        if self.route_origin(connection, resource, owner) != Some(content.0) {
            return Err("original native sender was replaced");
        }
        Ok(Some(resource))
    }

    /// Resolve the original, including hidden branches and deferred entries.
    pub(super) fn current_input(
        &self,
        owner: &AgentId,
        seq: u64,
    ) -> Result<&AgentEntry, &'static str> {
        self.session_runtime
            .agent_store
            .agent(owner.as_str())
            .and_then(|tree| tree.retained_entry(PersistedAgentEventSeq::new(seq)))
            .ok_or("unknown current message")
    }

    /// Default to the exact sender. A broader rule needs both bindings in
    /// the same catalog, not just a shared display prefix.
    pub(super) fn prepare_current(
        &self,
        owner: &RouteMember,
        seq: u64,
        source: &mut Option<String>,
    ) -> Result<Option<RouteResource>, &'static str> {
        let entry = self.current_input(&owner.agent, seq)?;
        match entry {
            AgentEntry::AgentMessage {
                direction: AgentMessageDirection::Inbound,
                kind: AgentMessageKind::Message,
                peer_review: None,
                sender_session_id: Some(session),
                sender_id,
                ..
            } => {
                let exact = format!("&{session}/@{sender_id}");
                let selected = source.get_or_insert_with(|| exact.clone());
                if *selected != exact && *selected != format!("&{session}") {
                    return Err("current message is from a different peer actor");
                }
                Ok(None)
            }
            AgentEntry::MessageFact {
                routed: Some(content),
                ..
            } => {
                let message = &content.1;
                if message.content_bytes() > subagents_tool::MAX_QUEUED_PEER_BYTES_PER_AGENT {
                    return Err(
                        "current message too large for local forwarding; assign future messages separately",
                    );
                }
                let exact = message.route_locator().ok_or("missing native source")?;
                let scope: RouteLocator =
                    source.get_or_insert_with(|| exact.to_string()).parse()?;
                if scope.instance() != exact.instance() {
                    return Err("different bridge source");
                }
                let resource = self
                    .checked_origin(owner, content)?
                    .ok_or("current sender is not advertised for main")?;
                Ok(Some(resource.clone()))
            }
            _ => Err("current must identify an incoming peer or native message"),
        }
    }

    /// Recheck the address after receive interception without cloning the body.
    pub(super) fn copy_source_is_current(&self, a: &RouteAssignment) -> bool {
        let Some(seq) = a.current else { return false };
        match self.current_input(&a.issuer.agent, seq) {
            Ok(AgentEntry::MessageFact {
                routed: Some(content),
                ..
            }) => self.checked_origin(&a.issuer, content).is_ok(),
            Ok(AgentEntry::AgentMessage { .. }) => true,
            _ => false,
        }
    }

    /// Bind the worker receipt to this assignment, not the sender's reusable
    /// transport ID. Repeating the explicit retry finds the same local receipt.
    pub(super) fn current_copy(
        &self,
        route: &Forwarding,
    ) -> Result<AgentMessageReceived, &'static str> {
        let a = &route.assignment;
        let entry = self.current_input(&a.issuer.agent, a.current.ok_or("no current message")?)?;
        let mut copy = AgentMessageReceived {
            kind: AgentMessageKind::Message,
            message_id: AgentMessageId::parse(format!("forward-{}", a.generation))
                .expect("fixed-size generation"),
            recipient_id: a.target.agent.clone(),
            sender_id: a.issuer.agent.clone(),
            sender_session_id: None,
            peer_address: None,
            intended_recipient: None,
            sender_notice: None,
            recipient_notice: None,
            message: Default::default(),
            delivery_delay: None,
            cli_origin: None,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            route_request: None,
            peer_review: None,
        };
        match entry {
            AgentEntry::AgentMessage {
                sender_id,
                sender_session_id,
                peer_address,
                intended_recipient,
                sender_notice,
                recipient_notice,
                message,
                ..
            } => {
                copy.sender_id = sender_id.clone();
                copy.sender_session_id = sender_session_id.clone();
                copy.peer_address = peer_address.clone();
                copy.intended_recipient = match peer_address {
                    Some(address) => address.mismatch(&copy.recipient_id),
                    None => intended_recipient
                        .as_ref()
                        .filter(|id| **id != copy.recipient_id),
                }
                .cloned();
                copy.sender_notice = sender_notice.clone();
                copy.recipient_notice = recipient_notice.clone();
                copy.message = message.clone();
            }
            AgentEntry::MessageFact {
                routed: Some(content),
                ..
            } => {
                self.checked_origin(&a.issuer, content)?;
                copy.message = content.1.clone();
            }
            _ => return Err("original current input unavailable"),
        }
        Ok(copy)
    }
}
