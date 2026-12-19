//! Live native authority. Ordinary role grants and selected delegations are
//! independent paths; a dispatch pins the chosen path through completion.
use tau_proto::{ObservationId, ToolUseState, ToolUseStatus};

use super::*;

mod arguments;
mod direct;
pub(in crate::harness) use direct::DirectMessage;
mod draft;
mod invoke;

#[derive(Clone)]
pub(super) struct Offer {
    destination: OutboundDestination,
    owner: RouteEndpoint,
}

#[derive(Clone, PartialEq, Eq)]
struct Grant {
    actor: RouteEndpoint,
    authority: RouteEndpoint,
    assignment: Option<ObservationId>,
}

#[derive(Clone)]
pub(super) struct Attempt {
    /// Original configured bridge, not just its transport address.
    instance: tau_proto::ExtensionInstanceId,
    /// Only an admitted text message can produce one directed sent fact.
    confirmation: Confirmation,
    pub(super) source: ConnectionId,
    pub(super) call: ToolCallId,
    handle: ObservationId,
    operation: String,
    grant: Grant,
    visible: ToolName,
    /// Recipient and text size captured before handing delivery to the bridge.
    display: Option<ToolUseState>,
}

/// Preserve the message summary, letting the terminal diagnostic label
/// failures.
pub(super) fn outbound_error_display(display: Option<ToolUseState>) -> Option<ToolUseState> {
    display.map(|mut display| {
        display.status = ToolUseStatus::Error;
        display.status_text.clear();
        display
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirmation {
    Unsupported,
    BeforeAdmission,
    Admitted,
    Submitted,
}

impl Harness {
    fn outbound_call_prompt(&self, call: &ToolCallId) -> Option<&tau_proto::AgentPromptId> {
        self.tool_routing
            .tool_runtime
            .exec_inner_calls
            .get(call)
            .map(|inner| &inner.prompt)
            .or_else(|| {
                self.prompt_coordination
                    .prompt_runtime
                    .tool_call_prompt(call)
            })
    }

    fn native_grant(
        &self,
        source: &ConnectionId,
        authority: &AgentId,
        action: &RouteAction,
    ) -> bool {
        let Some(provider) = self
            .tool_routing
            .registry
            .resolve_provider(action.backing.as_str())
        else {
            return false;
        };
        &provider.connection_id == source
            && self.tool_identity_is_authorized(&action.backing, Some(authority))
            && self
                .resolve_route_backing_for_agent(
                    self.tool_model_visible_name(&provider.tool),
                    authority,
                )
                .is_some_and(|s| s.name == action.backing)
    }

    /// Snapshot display metadata at canonical admission, never at replay.
    pub(in crate::harness) fn message_option_names(
        &mut self,
        source: &ConnectionId,
        message: &tau_proto::MessageDelivered,
    ) -> Option<Vec<String>> {
        if message.read_only {
            return None;
        }
        let locator = message.source_locator.as_ref()?;
        let actor = message.agent_id.as_str().parse::<AgentId>().ok()?;
        if let Some(direct) = self.direct_message_for(&actor, None, locator).ok()? {
            if &direct.connection != source {
                return None;
            }
            return Self::option_names(&direct.action());
        }
        let offer = self
            .extensions
            .channel_routes
            .catalogs
            .get(source)?
            .outbound
            .values()
            .find(|o| &o.destination.resource.locator == locator)?
            .clone();
        let action = offer
            .destination
            .actions
            .iter()
            .find(|a| a.name == "message")?;
        if !self.exposes_peer_message(&actor) {
            return None;
        }
        self.check_outbound_grant(source, &actor, &offer, action, SelectionMode::Advice)?;
        Self::option_names(action)
    }

    fn option_names(action: &RouteAction) -> Option<Vec<String>> {
        let properties = action.options.get("properties")?.as_object()?;
        // Never put schema descriptions or arbitrary punctuation into guidance.
        let mut names = properties
            .iter()
            .filter(|(name, schema)| {
                !name.is_empty()
                    && name.len() <= 64
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    && (schema.is_object() || schema.as_bool() == Some(true))
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        names.sort_unstable();
        Some(names)
    }

    fn outbound_grant(
        &mut self,
        source: &ConnectionId,
        actor: &AgentId,
        offer: &Offer,
        action: &RouteAction,
    ) -> Option<Grant> {
        self.check_outbound_grant(source, actor, offer, action, SelectionMode::Lookup)
    }

    fn check_outbound_grant(
        &mut self,
        source: &ConnectionId,
        actor: &AgentId,
        offer: &Offer,
        action: &RouteAction,
        mode: SelectionMode,
    ) -> Option<Grant> {
        let d = &offer.destination;
        if !self.session_runtime.turn_state.is_idle()
            || !self.agent_runtime.agent_registry.roster_valid
            || self.ui_runtime.shutdown_requested
            || self.session_runtime.shutdown_published
            || self.route_endpoint(&d.resource.ordinary).as_ref() != Some(&offer.owner)
        {
            return None;
        }
        let actor = self.route_endpoint(actor)?;
        if !self.tool_identity_is_authorized(&action.backing, Some(&actor.member.agent)) {
            return None;
        }
        let (authority, assignment) = if actor == offer.owner {
            (actor.clone(), None)
        } else {
            let instance = self.extensions.entries.get(source)?.name.clone();
            let ChannelRouteOutcome::Assigned {
                issuer,
                target,
                generation,
                ..
            } = self.select_native_channel(source, &instance, &d.resource, mode)
            else {
                return None;
            };
            if target != actor || issuer != offer.owner {
                return None;
            }
            (issuer, Some(generation))
        };
        if !self.native_grant(source, &authority.member.agent, action) {
            return None;
        }
        Some(Grant {
            actor,
            authority,
            assignment,
        })
    }

    fn lookup_offer(&self, source: &ConnectionId, handle: ObservationId) -> Option<Offer> {
        self.extensions
            .channel_routes
            .catalogs
            .get(source)?
            .outbound
            .get(&handle)
            .cloned()
    }

    pub(super) fn outbound_request(
        &mut self,
        source: &ConnectionId,
        instance: &tau_proto::ExtensionName,
        request: &OutboundRequest,
    ) -> ChannelRouteOutcome {
        let result = match request {
            OutboundRequest::Offer { destination } => {
                self.offer_outbound(source, instance, destination)
            }
            OutboundRequest::Retire { destination } => {
                if let Some(cat) = self.extensions.channel_routes.catalogs.get_mut(source) {
                    cat.outbound.remove(destination);
                }
                Ok(ChannelRouteOutcome::Updated)
            }
            OutboundRequest::Admit { attempt } => self.admit_outbound(source, *attempt, None),
            OutboundRequest::AdmitSubject { attempt, scope } => {
                self.admit_outbound(source, *attempt, Some(scope))
            }
            OutboundRequest::Finish { attempt, receipt } => {
                self.finish_outbound(source, *attempt, receipt)
            }
        };
        result.unwrap_or_else(|reason| ChannelRouteOutcome::Rejected {
            reason: reason.to_owned(),
        })
    }

    fn offer_outbound(
        &mut self,
        source: &ConnectionId,
        instance: &tau_proto::ExtensionName,
        d: &OutboundDestination,
    ) -> Result<ChannelRouteOutcome, &'static str> {
        if d.requestable
            && !self
                .runtime_io
                .bus
                .protocol_version(source)
                .is_some_and(tau_proto::ProtocolVersion::supports_requestable_offers)
        {
            return Err("requestable native offers require protocol 29.23");
        }
        if d.resource.locator.instance() != instance.as_str()
            || !arguments::valid_actions(&d.actions)
            || (d.requestable && !d.actions.iter().any(|a| a.name == "message"))
        {
            return Err("invalid native destination or action descriptors");
        }
        let owner = self
            .route_endpoint(&d.resource.ordinary)
            .ok_or("ordinary actor unavailable")?;
        let cat = self
            .extensions
            .channel_routes
            .catalogs
            .entry(source.clone())
            .or_default();
        if cat.outbound.len() >= 1024
            || cat.outbound.values().any(|o| {
                o.destination.key == d.key || o.destination.resource.locator == d.resource.locator
            })
        {
            return Err("duplicate native destination or outbound catalog full");
        }
        let handle = ObservationId::random();
        cat.outbound.insert(
            handle,
            Offer {
                destination: d.clone(),
                owner,
            },
        );
        Ok(ChannelRouteOutcome::Offered {
            address: d.resource.locator.message_address(),
            handle,
        })
    }

    fn tracked_attempt(&self, source: &ConnectionId, id: ObservationId) -> Option<Attempt> {
        self.extensions
            .channel_routes
            .attempts
            .get(&id)
            .filter(|a| {
                &a.source == source
                    && self
                        .extensions
                        .entries
                        .get(source)
                        .is_some_and(|entry| entry.instance_id == a.instance)
                    && self.live_internal_call_owner(
                        &a.call,
                        if a.operation == "message" {
                            "message"
                        } else {
                            "channel_action"
                        },
                    ) == Some(&a.grant.actor.member.agent)
                    && self
                        .tool_routing
                        .tool_runtime
                        .pending_tools
                        .contains_key(&a.call)
            })
            .cloned()
    }

    fn admit_outbound(
        &mut self,
        source: &ConnectionId,
        id: ObservationId,
        subject: Option<&NativeScope>,
    ) -> Result<ChannelRouteOutcome, &'static str> {
        let a = self
            .tracked_attempt(source, id)
            .ok_or("outbound attempt unavailable")?;
        let mut offer = self
            .lookup_offer(source, a.handle)
            .ok_or("outbound address retired")?;
        if let Some(scope) = subject {
            if !offer
                .destination
                .resource
                .scope
                .covers_in_same_bridge(scope)
            {
                return Err("native subject outside offered lane");
            }
            offer.destination.resource.scope = scope.clone();
        }
        let action = offer
            .destination
            .actions
            .iter()
            .find(|op| op.name == a.operation)
            .ok_or("operation unavailable")?;
        if self
            .outbound_grant(source, &a.grant.actor.member.agent, &offer, action)
            .as_ref()
            != Some(&a.grant)
        {
            return Err("outbound authority changed");
        }
        if let Some(attempt) = self.extensions.channel_routes.attempts.get_mut(&id)
            && attempt.confirmation == Confirmation::BeforeAdmission
        {
            attempt.confirmation = Confirmation::Admitted;
        }
        Ok(ChannelRouteOutcome::Updated)
    }

    /// Consume one admitted confirmation, without authorizing any new effect.
    pub(super) fn take_sent_basis(
        &mut self,
        source: &ConnectionId,
        id: ObservationId,
        actor: &tau_proto::MessageAgentTarget,
    ) -> Option<DirectedBasis> {
        let attempt = self.tracked_attempt(source, id)?;
        if attempt.confirmation != Confirmation::Admitted
            || attempt.grant.actor.member.agent.as_str() != actor.as_str()
        {
            return None;
        }
        self.extensions
            .channel_routes
            .attempts
            .get_mut(&id)?
            .confirmation = Confirmation::Submitted;
        Some(DirectedBasis::Sent {
            attempt: id,
            actor: attempt.grant.actor,
            authority: attempt.grant.authority,
        })
    }

    /// Recheck attribution, not today's permission to send another message.
    pub(super) fn submitted_sent_is_current(
        &self,
        source: &ConnectionId,
        id: ObservationId,
        actor: &RouteEndpoint,
        authority: &RouteEndpoint,
    ) -> bool {
        self.tracked_attempt(source, id).is_some_and(|a| {
            a.confirmation == Confirmation::Submitted
                && &a.grant.actor == actor
                && &a.grant.authority == authority
        }) && self.route_endpoint(&actor.member.agent).as_ref() == Some(actor)
            && self.route_endpoint(&authority.member.agent).as_ref() == Some(authority)
    }

    fn finish_outbound(
        &mut self,
        source: &ConnectionId,
        id: ObservationId,
        receipt: &OutboundReceipt,
    ) -> Result<ChannelRouteOutcome, &'static str> {
        let a = self
            .tracked_attempt(source, id)
            .ok_or("outbound attempt unavailable")?;
        self.extensions.channel_routes.attempts.remove(&id);
        let actor = &a.grant.actor.member.agent;
        match receipt {
            OutboundReceipt::Confirmed(value) => self.finish_harness_owned_tool_with_cbor_result(
                actor,
                a.call,
                a.visible,
                tau_proto::ToolType::Function,
                tau_proto::json_to_cbor(value),
                a.display,
            ),
            other => {
                let message = match other {
                    OutboundReceipt::Refused(value) => format!("refused: {value}"),
                    OutboundReceipt::Partial(s) => format!("partial: {s}"),
                    OutboundReceipt::Unknown(s) => format!("unknown: {s}"),
                    OutboundReceipt::NotStarted(s) => format!("not_started: {s}"),
                    OutboundReceipt::Confirmed(_) => unreachable!(),
                };
                self.finish_harness_owned_tool_with_display_error(
                    actor,
                    a.call,
                    a.visible,
                    tau_proto::ToolType::Function,
                    message,
                    None,
                    outbound_error_display(a.display),
                );
            }
        }
        Ok(ChannelRouteOutcome::Updated)
    }

    /// Losing a native responder leaves an uncertain outcome. Only its typed
    /// finish operation can otherwise close this harness-owned call.
    pub(in crate::harness) fn fail_outbound_on_disconnect(&mut self, source: &ConnectionId) {
        let ids = self
            .extensions
            .channel_routes
            .attempts
            .iter()
            .filter_map(|(id, a)| (&a.source == source).then_some(*id))
            .collect::<Vec<_>>();
        for id in ids {
            let _ = self.finish_outbound(
                source,
                id,
                &OutboundReceipt::Unknown("bridge disconnected".into()),
            );
            self.extensions.channel_routes.attempts.remove(&id);
        }
    }
}
