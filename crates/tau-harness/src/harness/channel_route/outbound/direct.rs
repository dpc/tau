//! An explicit role grant can expose a bridge's native function through
//! `message`. Neither incoming messages nor assignments create this grant.
use tau_proto::{AgentPromptId, ToolSpec};

use super::*;
use crate::harness::interception::StartGuard;

/// Frozen independent grant for one alias namespace.
#[derive(Clone, PartialEq)]
pub(in crate::harness) struct DirectMessage {
    /// Selected hidden declaration, including its public argument schema.
    pub(in crate::harness) spec: ToolSpec,
    /// Connection that selected this bridge instance.
    pub(in crate::harness) connection: ConnectionId,
}

fn descriptor(spec: &ToolSpec) -> Option<RouteAction> {
    let schema = spec.parameters.as_ref()?;
    let properties = schema.get("properties")?;
    let required = schema.get("required")?.as_array()?;
    if spec.tool_type != tau_proto::ToolType::Function
        || !spec.is_route_backing_only()
        || spec.tags.iter().any(|t| t.as_str() == "live-handoff")
        || schema.get("type")? != "object"
        || properties.get("recipient_id")?.get("type")? != "string"
        || !required.iter().any(|k| k == "recipient_id")
    {
        return None;
    }
    let modes: Vec<AttachmentMode> = match properties.get("attachment_mode") {
        Some(mode) => serde_json::from_value(mode.get("enum")?.clone()).ok()?,
        None => vec![],
    };
    let action = RouteAction {
        name: "message".into(),
        backing: spec.name.clone(),
        options: properties.get("options")?.clone(),
        attachments_only: !modes.is_empty() && !required.iter().any(|k| k == "message"),
        modes,
    };
    arguments::valid_actions(std::slice::from_ref(&action)).then_some(action)
}

impl DirectMessage {
    pub(super) fn action(&self) -> RouteAction {
        descriptor(&self.spec).expect("validated direct message registration")
    }
}

impl Harness {
    /// Recheck before broadcast, including starts delayed across a reconnect.
    pub(in crate::harness) fn direct_start_current(
        &self,
        context: &interception::PeerPublicationContext,
        event: &Event,
    ) -> bool {
        let Some(StartGuard::Direct(expected)) = context.start_guard.as_ref() else {
            return !matches!(event,Event::ToolStarted(s) if self.tool_routing.registry.resolve_provider(s.tool_name.as_str())
                .is_some_and(|p|p.tool.is_direct_message_backing()));
        };
        if !matches!(event, Event::ToolStarted(actual) if actual == expected.as_ref()) {
            return false;
        }
        let runtime = &self.tool_routing.tool_runtime;
        let call = &expected.call_id;
        let Some(actor) = runtime
            .tool_agents
            .get(call)
            .or_else(|| runtime.peer_internal_tool_agents.get(call))
        else {
            return false;
        };
        let prompt = self.outbound_call_prompt(call);
        self.tool_owner_agent_id(actor) == expected.agent_id
            && matches!(self.resolve_direct_message(actor,prompt,&ToolName::new("message"),&expected.arguments),
                Ok(Some(d)) if d.spec.name==expected.tool_name && runtime.pending_tool_providers.get(call)==Some(&d.connection))
    }

    /// Deferred queue teardown leaves ordinary calls to lifecycle cleanup.
    pub(in crate::harness) fn reject_discarded_start(
        &mut self,
        context: &interception::PeerPublicationContext,
    ) {
        if !matches!(context.start_guard.as_ref(), Some(StartGuard::Ordinary(..))) {
            self.reject_invalid_start(context);
        }
    }

    /// Never use the replacement's identity to choose the terminal owner.
    pub(in crate::harness) fn reject_invalid_start(
        &mut self,
        context: &interception::PeerPublicationContext,
    ) {
        if context.exec.is_some() {
            self.reject_dropped_exec_publication(context);
            return;
        }
        let (call, originator, source) = match context.start_guard.as_ref() {
            Some(StartGuard::Direct(start)) => (&start.call_id, &start.originator, None),
            Some(StartGuard::Ordinary(owner)) => (
                &owner.0,
                &owner.1,
                Some(crate::harness::harness_connection_id()),
            ),
            None => return,
        };
        let runtime = &self.tool_routing.tool_runtime;
        let actor = runtime.tool_agents.get(call).cloned();
        let Some(pending) = runtime.pending_tools.get(call) else {
            return;
        };
        self.publish_terminal_tool_error(
            actor.as_ref(),
            source,
            ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id: call.clone(),
                tool_name: pending.name.clone(),
                tool_type: pending.tool_type,
                message: "tool start was rejected".into(),
                details: None,
                display: None,
                originator: originator.clone(),
            },
        );
    }

    fn supports_direct_message(&self, id: &ConnectionId) -> bool {
        self.extensions.entries.get(id).is_some_and(|e| {
            e.peer_capabilities
                .contains(&tau_proto::PeerCapability::MessageBridge)
        }) && self
            .runtime_io
            .bus
            .protocol_version(id)
            .is_some_and(tau_proto::ProtocolVersion::supports_direct_message_backing)
    }

    pub(in crate::harness) fn valid_direct_registration(
        &self,
        id: &ConnectionId,
        spec: &ToolSpec,
    ) -> bool {
        let conflict =
            |other: &ToolSpec| other.name != spec.name && other.is_direct_message_backing();
        self.supports_direct_message(id)
            && self.tool_model_visible_name(spec).as_str() != "message"
            && descriptor(spec).is_some()
            && !self
                .extensions
                .activation_staging
                .get(id)
                .is_some_and(|s| s.tool_registrations.iter().any(|r| conflict(&r.tool)))
            && !self
                .tool_routing
                .registry
                .all_tool_providers()
                .into_iter()
                .any(|p| &p.connection_id == id && conflict(&p.tool))
    }

    pub(in crate::harness) fn freeze_direct_message(
        &self,
        spec: ToolSpec,
    ) -> Option<(String, DirectMessage)> {
        let provider = self
            .tool_routing
            .registry
            .resolve_provider(spec.name.as_str())?;
        let connection = provider.connection_id.clone();
        let entry = self.extensions.entries.get(&connection)?;
        Some((entry.name.to_string(), DirectMessage { spec, connection }))
    }

    /// A frozen grant and live selection must agree, including absence.
    /// Stale prompts cannot switch between direct dispatch and scoped offers.
    pub(super) fn direct_message_for(
        &self,
        actor: &AgentId,
        prompt: Option<&AgentPromptId>,
        locator: &RouteLocator,
    ) -> Result<Option<DirectMessage>, &'static str> {
        let mut segments = locator.segments();
        if !matches!(segments.next(), Some((None, _))) || segments.next().is_some() {
            return Ok(None);
        }
        let instance = locator.instance();
        let live = self
            .tool_routing
            .registry
            .all_tool_providers()
            .into_iter()
            .find(|p| {
                p.tool.is_direct_message_backing()
                    && self
                        .extensions
                        .entries
                        .get(&p.connection_id)
                        .is_some_and(|e| e.name.as_str() == instance)
            })
            .filter(|p| {
                self.tool_identity_is_authorized(&p.tool.name, Some(actor))
                    && self
                        .resolve_route_backing_for_agent(
                            self.tool_model_visible_name(&p.tool),
                            actor,
                        )
                        .as_ref()
                        == Some(&p.tool)
                    && self.exposes_peer_message(actor)
            })
            .map(|p| DirectMessage {
                spec: p.tool.clone(),
                connection: p.connection_id.clone(),
            });
        if let Some(prompt) = prompt {
            let frozen = self
                .prompt_coordination
                .prompt_runtime
                .tool_routing
                .direct_messages
                .get(prompt)
                .and_then(|m| m.get(instance));
            if frozen != live.as_ref() {
                return Err("message backing changed");
            }
        }
        if let Some(direct) = &live
            && (!self.supports_direct_message(&direct.connection)
                || self.extensions.entries[&direct.connection].state != ExtensionState::Ready
                || self.ui_runtime.shutdown_requested
                || self.session_runtime.shutdown_published)
        {
            return Err("message backing unavailable");
        }
        Ok(live)
    }

    pub(in crate::harness) fn resolve_direct_message(
        &self,
        actor: &AgentId,
        prompt: Option<&AgentPromptId>,
        name: &ToolName,
        args: &CborValue,
    ) -> Result<Option<DirectMessage>, &'static str> {
        if name.as_str() != "message" {
            return Ok(None);
        }
        let Some(address) = tau_proto::cbor_text_field(args, "recipient_id")
            .filter(|s| Self::native_message_address(s))
        else {
            return Ok(None);
        };
        let Ok(locator) = RouteLocator::parse_tool_address(&address) else {
            return Ok(None);
        };
        let Some(direct) = self.direct_message_for(actor, prompt, &locator)? else {
            return Ok(None);
        };
        let native = arguments::parse_message(args).map_err(|_| "invalid native message")?;
        native
            .validate_direct(&direct.action())
            .map_err(|_| "invalid native message arguments")?;
        // Validate the backing's whole schema against the original call. In
        // particular, omitted options are not an explicitly empty object.
        tau_proto::validate_tool_arguments(&direct.spec, args)
            .map_err(|_| "invalid bridge message arguments")?;
        Ok(Some(direct))
    }
}
